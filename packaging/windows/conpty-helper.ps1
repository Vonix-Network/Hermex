#Requires -Version 5.1
<#
.SYNOPSIS
Run one command on a Windows pseudo-console (ConPTY) and return its result as JSON.

.DESCRIPTION
Invoked by the Rust pty backend as:
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File conpty-helper.ps1 -Spec <json>

The spec JSON fields are: command, cwd (or null), shell, env (name/value map),
rows, cols, timeout_ms, output_limit_bytes. Output is the merged pseudo-console
stream (stdout_b64); a pseudo-console has one output stream, so stderr_b64 is
always empty. The process tree is terminated with taskkill on timeout.
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$Spec
)

$ErrorActionPreference = "Stop"

try {
    $specObject = $Spec | ConvertFrom-Json
} catch {
    [Console]::Error.WriteLine("conpty-helper: invalid -Spec JSON: $($_.Exception.Message)")
    exit 2
}

$cs = @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public static class ConPtyBridge
{
    private const uint EXTENDED_STARTUPINFO_PRESENT = 0x00080000;
    private const uint CREATE_UNICODE_ENVIRONMENT = 0x00000400;
    private const uint HANDLE_FLAG_INHERIT = 0x00000001;
    private const uint WAIT_TIMEOUT = 0x00000102;
    private const int PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE = 0x00020016;

    [StructLayout(LayoutKind.Sequential)]
    public struct COORD
    {
        public short X;
        public short Y;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct SECURITY_ATTRIBUTES
    {
        public int nLength;
        public IntPtr lpSecurityDescriptor;
        public bool bInheritHandle;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct STARTUPINFO
    {
        public int cb;
        public string lpReserved;
        public string lpDesktop;
        public string lpTitle;
        public int dwX;
        public int dwY;
        public int dwXSize;
        public int dwYSize;
        public int dwXCountChars;
        public int dwYCountChars;
        public int dwFillAttribute;
        public int dwFlags;
        public short wShowWindow;
        public short cbReserved2;
        public IntPtr lpReserved2;
        public IntPtr hStdInput;
        public IntPtr hStdOutput;
        public IntPtr hStdError;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct STARTUPINFOEX
    {
        public STARTUPINFO StartupInfo;
        public IntPtr lpAttributeList;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct PROCESS_INFORMATION
    {
        public IntPtr hProcess;
        public IntPtr hThread;
        public int dwProcessId;
        public int dwThreadId;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CreatePipe(
        out IntPtr hReadPipe,
        out IntPtr hWritePipe,
        ref SECURITY_ATTRIBUTES lpPipeAttributes,
        uint nSize);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool SetHandleInformation(IntPtr hObject, uint dwMask, uint dwFlags);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(IntPtr hObject);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern int CreatePseudoConsole(
        COORD size,
        IntPtr hInput,
        IntPtr hOutput,
        uint dwFlags,
        out IntPtr phPC);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern int ResizePseudoConsole(IntPtr hPC, COORD size);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern void ClosePseudoConsole(IntPtr hPC);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool InitializeProcThreadAttributeList(
        IntPtr lpAttributeList,
        int dwAttributeCount,
        int dwFlags,
        ref IntPtr lpSize);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool UpdateProcThreadAttribute(
        IntPtr lpAttributeList,
        uint dwFlags,
        IntPtr attribute,
        IntPtr lpValue,
        IntPtr cbSize,
        IntPtr lpPreviousValue,
        IntPtr lpReturnSize);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern void DeleteProcThreadAttributeList(IntPtr lpAttributeList);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool CreateProcessW(
        string lpApplicationName,
        StringBuilder lpCommandLine,
        IntPtr lpProcessAttributes,
        IntPtr lpThreadAttributes,
        bool bInheritHandles,
        uint dwCreationFlags,
        IntPtr lpEnvironment,
        string lpCurrentDirectory,
        ref STARTUPINFOEX lpStartupInfo,
        out PROCESS_INFORMATION lpProcessInformation);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetExitCodeProcess(IntPtr hProcess, out uint lpExitCode);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool TerminateProcess(IntPtr hProcess, uint uExitCode);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool ReadFile(
        IntPtr hFile,
        byte[] lpBuffer,
        uint nNumberOfBytesToRead,
        out uint lpNumberOfBytesRead,
        IntPtr lpOverlapped);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool WriteFile(
        IntPtr hFile,
        byte[] lpBuffer,
        uint nNumberOfBytesToWrite,
        out uint lpNumberOfBytesWritten,
        IntPtr lpOverlapped);

    private sealed class BoundedBuffer
    {
        private readonly int headCap;
        private readonly int tailCap;
        private readonly object gate = new object();
        private readonly List<byte> head = new List<byte>();
        private readonly Queue<byte> tail = new Queue<byte>();
        private long totalBytes;

        public BoundedBuffer(int limit)
        {
            int safe = limit < 1 ? 1 : limit;
            headCap = safe / 2 + safe % 2;
            tailCap = safe - headCap;
        }

        public void Push(byte[] data, int count)
        {
            lock (gate)
            {
                totalBytes += count;
                int offset = 0;
                int headRoom = headCap - head.Count;
                int take = Math.Min(headRoom, count);
                for (int i = 0; i < take; i++)
                {
                    head.Add(data[i]);
                }
                offset = take;
                if (tailCap > 0)
                {
                    for (int i = offset; i < count; i++)
                    {
                        if (tail.Count == tailCap)
                        {
                            tail.Dequeue();
                        }
                        tail.Enqueue(data[i]);
                    }
                }
            }
        }

        public byte[] Render(out long total, out bool truncated)
        {
            lock (gate)
            {
                total = totalBytes;
                truncated = totalBytes > (long)(headCap + tailCap);
                if (!truncated)
                {
                    byte[] exact = new byte[head.Count + tail.Count];
                    head.CopyTo(exact, 0);
                    tail.CopyTo(exact, head.Count);
                    return exact;
                }
                long omitted = totalBytes - (long)(head.Count + tail.Count);
                if (omitted < 0) omitted = 0;
                byte[] marker = Encoding.ASCII.GetBytes(
                    "\n[... " + omitted + " bytes truncated; head and tail retained ...]\n");
                byte[] rendered = new byte[head.Count + marker.Length + tail.Count];
                head.CopyTo(rendered, 0);
                Buffer.BlockCopy(marker, 0, rendered, head.Count, marker.Length);
                tail.CopyTo(rendered, head.Count + marker.Length);
                return rendered;
            }
        }
    }

    private static string Base64(byte[] data)
    {
        return Convert.ToBase64String(data);
    }

    public static string Run(
        string command,
        string cwd,
        string shell,
        string[] envNames,
        string[] envValues,
        short rows,
        short cols,
        int timeoutMs,
        int outputLimitBytes)
    {
        IntPtr inputRead = IntPtr.Zero;
        IntPtr inputWrite = IntPtr.Zero;
        IntPtr outputRead = IntPtr.Zero;
        IntPtr outputWrite = IntPtr.Zero;
        IntPtr hPC = IntPtr.Zero;
        IntPtr attrList = IntPtr.Zero;
        IntPtr envBlock = IntPtr.Zero;
        PROCESS_INFORMATION processInfo = new PROCESS_INFORMATION();
        bool created = false;
        BoundedBuffer buffer = new BoundedBuffer(outputLimitBytes);

        try
        {
            SECURITY_ATTRIBUTES sa = new SECURITY_ATTRIBUTES();
            sa.nLength = Marshal.SizeOf(typeof(SECURITY_ATTRIBUTES));
            sa.bInheritHandle = true;

            if (!CreatePipe(out inputRead, out inputWrite, ref sa, 0))
                throw new Exception("CreatePipe(input) failed: " + Marshal.GetLastWin32Error());
            if (!CreatePipe(out outputRead, out outputWrite, ref sa, 0))
                throw new Exception("CreatePipe(output) failed: " + Marshal.GetLastWin32Error());
            SetHandleInformation(inputWrite, HANDLE_FLAG_INHERIT, 0);
            SetHandleInformation(outputRead, HANDLE_FLAG_INHERIT, 0);

            COORD size = new COORD();
            size.X = cols;
            size.Y = rows;

            int hr = CreatePseudoConsole(size, inputRead, outputWrite, 0, out hPC);
            if (hr != 0)
                throw new Exception("CreatePseudoConsole failed: 0x" + hr.ToString("X8"));
            ResizePseudoConsole(hPC, size);

            IntPtr attrSize = IntPtr.Zero;
            InitializeProcThreadAttributeList(IntPtr.Zero, 1, 0, ref attrSize);
            attrList = Marshal.AllocHGlobal(attrSize);
            if (!InitializeProcThreadAttributeList(attrList, 1, 0, ref attrSize))
                throw new Exception("InitializeProcThreadAttributeList failed: " + Marshal.GetLastWin32Error());

            IntPtr ptyValue = Marshal.AllocHGlobal(IntPtr.Size);
            Marshal.WriteIntPtr(ptyValue, hPC);
            if (!UpdateProcThreadAttribute(
                attrList, 0, (IntPtr)PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                ptyValue, (IntPtr)IntPtr.Size, IntPtr.Zero, IntPtr.Zero))
            {
                Marshal.FreeHGlobal(ptyValue);
                throw new Exception("UpdateProcThreadAttribute failed: " + Marshal.GetLastWin32Error());
            }

            STARTUPINFOEX si = new STARTUPINFOEX();
            si.StartupInfo.cb = Marshal.SizeOf(typeof(STARTUPINFOEX));
            si.lpAttributeList = attrList;

            StringBuilder cmdLine = new StringBuilder();
            string shellPath = string.IsNullOrEmpty(shell) ? "cmd.exe" : shell;
            cmdLine.Append('"').Append(shellPath).Append('"');
            cmdLine.Append(" /C ");
            cmdLine.Append(command);

            List<string> envEntries = new List<string>();
            for (int i = 0; i < envNames.Length; i++)
            {
                string name = envNames[i];
                if (string.IsNullOrEmpty(name) || name.IndexOf('=') >= 0 || name.IndexOf('\0') >= 0)
                    continue;
                envEntries.Add(name + "=" + envValues[i]);
            }
            envEntries.Sort(StringComparer.OrdinalIgnoreCase);
            int bytes = 2;
            for (int i = 0; i < envEntries.Count; i++)
            {
                bytes += Encoding.Unicode.GetByteCount(envEntries[i] + "\0");
            }
            envBlock = Marshal.AllocHGlobal(bytes);
            byte[] blockBytes = new byte[bytes];
            int pos = 0;
            for (int i = 0; i < envEntries.Count; i++)
            {
                byte[] entry = Encoding.Unicode.GetBytes(envEntries[i] + "\0");
                Buffer.BlockCopy(entry, 0, blockBytes, pos, entry.Length);
                pos += entry.Length;
            }
            Marshal.Copy(blockBytes, 0, envBlock, bytes);

            uint flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
            if (!CreateProcessW(
                shellPath,
                cmdLine,
                IntPtr.Zero,
                IntPtr.Zero,
                false,
                flags,
                envBlock,
                string.IsNullOrEmpty(cwd) ? null : cwd,
                ref si,
                out processInfo))
            {
                Marshal.FreeHGlobal(ptyValue);
                throw new Exception("CreateProcessW failed: " + Marshal.GetLastWin32Error());
            }
            Marshal.FreeHGlobal(ptyValue);
            created = true;

            CloseHandle(inputRead);
            inputRead = IntPtr.Zero;
            CloseHandle(outputWrite);
            outputWrite = IntPtr.Zero;

            Thread reader = new Thread(delegate()
            {
                byte[] chunk = new byte[8192];
                uint got;
                while (ReadFile(outputRead, chunk, (uint)chunk.Length, out got, IntPtr.Zero) && got > 0)
                {
                    buffer.Push(chunk, (int)got);
                }
            });
            reader.IsBackground = true;
            reader.Start();

            uint wait = WaitForSingleObject(processInfo.hProcess, unchecked((uint)timeoutMs));
            bool timedOut = wait == WAIT_TIMEOUT;
            uint exitCode = 0;

            if (timedOut)
            {
                try
                {
                    Process killer = new Process();
                    killer.StartInfo.FileName = "taskkill";
                    killer.StartInfo.Arguments = "/PID " + processInfo.dwProcessId + " /T /F";
                    killer.StartInfo.UseShellExecute = false;
                    killer.StartInfo.CreateNoWindow = true;
                    killer.Start();
                    killer.WaitForExit(2000);
                }
                catch
                {
                    // Best effort; TerminateProcess below still ends the shell.
                }
                TerminateProcess(processInfo.hProcess, 124);
                WaitForSingleObject(processInfo.hProcess, 2000);
            }
            GetExitCodeProcess(processInfo.hProcess, out exitCode);
            if (timedOut)
            {
                exitCode = 124;
            }

            ClosePseudoConsole(hPC);
            hPC = IntPtr.Zero;
            reader.Join(2000);

            long total;
            bool truncated;
            byte[] rendered = buffer.Render(out total, out truncated);
            if (timedOut)
            {
                exitCode = 124;
            }

            StringBuilder json = new StringBuilder();
            json.Append("{");
            json.Append("\"stdout_b64\":\"").Append(Base64(rendered)).Append("\",");
            json.Append("\"stderr_b64\":\"\",");
            json.Append("\"exit_code\":").Append((int)exitCode).Append(",");
            json.Append("\"signal\":null,");
            json.Append("\"timed_out\":").Append(timedOut ? "true" : "false").Append(",");
            json.Append("\"truncated\":").Append(truncated ? "true" : "false").Append(",");
            json.Append("\"stdout_bytes\":").Append(total).Append(",");
            json.Append("\"stderr_bytes\":0,");
            json.Append("\"stdout_truncated\":").Append(truncated ? "true" : "false").Append(",");
            json.Append("\"stderr_truncated\":false");
            json.Append("}");
            return json.ToString();
        }
        finally
        {
            if (inputRead != IntPtr.Zero) CloseHandle(inputRead);
            if (inputWrite != IntPtr.Zero) CloseHandle(inputWrite);
            if (outputRead != IntPtr.Zero) CloseHandle(outputRead);
            if (outputWrite != IntPtr.Zero) CloseHandle(outputWrite);
            if (hPC != IntPtr.Zero) ClosePseudoConsole(hPC);
            if (created)
            {
                if (processInfo.hThread != IntPtr.Zero) CloseHandle(processInfo.hThread);
                if (processInfo.hProcess != IntPtr.Zero) CloseHandle(processInfo.hProcess);
            }
            if (attrList != IntPtr.Zero)
            {
                DeleteProcThreadAttributeList(attrList);
                Marshal.FreeHGlobal(attrList);
            }
            if (envBlock != IntPtr.Zero) Marshal.FreeHGlobal(envBlock);
        }
    }
}
'@

try {
    if (-not ("ConPtyBridge" -as [type])) {
        Add-Type -TypeDefinition $cs -Language CSharp
    }

    $command = [string]$specObject.command
    $cwd = if ($null -eq $specObject.cwd) { "" } else { [string]$specObject.cwd }
    $shell = if ($null -eq $specObject.shell) { "cmd.exe" } else { [string]$specObject.shell }
    $rows = if ($null -eq $specObject.rows) { 30 } else { [int]$specObject.rows }
    $cols = if ($null -eq $specObject.cols) { 120 } else { [int]$specObject.cols }
    $timeoutMs = if ($null -eq $specObject.timeout_ms) { 30000 } else { [int64]$specObject.timeout_ms }
    if ($timeoutMs -gt [int]::MaxValue) { $timeoutMs = [int]::MaxValue }
    if ($timeoutMs -lt 1) { $timeoutMs = 1 }
    $limit = if ($null -eq $specObject.output_limit_bytes) { 65536 } else { [int]$specObject.output_limit_bytes }
    if ($limit -lt 1) { $limit = 1 }

    $names = New-Object System.Collections.Generic.List[string]
    $values = New-Object System.Collections.Generic.List[string]
    if ($null -ne $specObject.env) {
        foreach ($property in $specObject.env.PSObject.Properties) {
            $names.Add([string]$property.Name)
            $values.Add([string]$property.Value)
        }
    }

    $json = [ConPtyBridge]::Run(
        $command, $cwd, $shell,
        $names.ToArray(), $values.ToArray(),
        [int16]$rows, [int16]$cols, [int]$timeoutMs, $limit)
    [Console]::Out.WriteLine($json)
    exit 0
} catch {
    [Console]::Error.WriteLine("conpty-helper: $($_.Exception.Message)")
    exit 1
}
