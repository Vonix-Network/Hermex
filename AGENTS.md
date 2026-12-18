
## Windows Cross-Testing Policy (Ubuntu Host)

When working on this Rust repository from Ubuntu:
1. You may use `cargo test --target x86_64-pc-windows-gnu` (via MinGW+Wine) or `cross test --target x86_64-pc-windows-gnu` for fast compile/smoke checks of `#[cfg(windows)]` code.
2. Never claim that passing Wine/GNU tests guarantees correctness or safety on real Windows.
3. Explicitly alert the owner whenever a change touches code that Wine or `gnu` cannot reliably validate, including:
   - `unsafe` blocks or Win32/FFI bindings
   - `x86_64-pc-windows-msvc`-specific behavior, CRT, or unwinding
   - Filesystem locking, permissions/ACLs, case sensitivity, symlinks, or long paths
   - Concurrency, async I/O (IOCP), named pipes, sockets, or process/handle inheritance
   - Windows services, registry, UAC, sandboxing, or AppContainer/Job Objects
4. When flagging one of the items above, state what must be verified on a real Windows runner or VM (and note if `miri` or additional CI checks are recommended).
