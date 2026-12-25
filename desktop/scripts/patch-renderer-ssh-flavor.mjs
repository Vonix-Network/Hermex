#!/usr/bin/env node
// Hermex-only renderer patch: add the remote SSH "Target installation" flavor toggle
// (Hermex / Hermes / Auto) to the upstream Settings → Gateway SSH form. Applied to the
// upstream checkout before the renderer build; the rest of the upstream UI stays 1:1.
import fs from 'node:fs'
import path from 'node:path'

const root = process.argv[2]
if (!root) {
  console.error('usage: patch-renderer-ssh-flavor.mjs <upstream-checkout>')
  process.exit(2)
}

function apply(file, replacements, marker = 'sshRemoteFlavor') {
  if (!fs.existsSync(file)) {
    console.error(`missing file: ${file}`)
    process.exit(1)
  }
  let text = fs.readFileSync(file, 'utf8')
  if (text.includes(marker)) {
    return false
  }
  for (const [before, after] of replacements) {
    if (!text.includes(before)) {
      console.error(`patch anchor not found in ${file}: ${before.slice(0, 90).replace(/\n/g, '\\n')}`)
      process.exit(1)
    }
    text = text.split(before).join(after)
  }
  fs.writeFileSync(file, text)
  return true
}

apply(path.join(root, 'apps/desktop/src/app/settings/gateway-settings.tsx'), [
  [
    "  sshRemoteHermesPath: string\n  sshRemoteProfile: string\n}",
    "  sshRemoteHermesPath: string\n  sshRemoteProfile: string\n  sshRemoteFlavor: 'auto' | 'hermes' | 'hermex'\n}"
  ],
  [
    "  sshRemoteHermesPath: '',\n  sshRemoteProfile: ''\n}",
    "  sshRemoteHermesPath: '',\n  sshRemoteProfile: '',\n  sshRemoteFlavor: 'auto'\n}"
  ],
  [
    "    state.sshRemoteHermesPath,\n    state.sshRemoteProfile\n  ])",
    "    state.sshRemoteHermesPath,\n    state.sshRemoteFlavor,\n    state.sshRemoteProfile\n  ])"
  ],
  [
    "          sshRemoteHermesPath: state.sshRemoteHermesPath.trim(),\n          // A blank clears an existing remote-profile mapping.",
    "          sshRemoteHermesPath: state.sshRemoteHermesPath.trim(),\n          sshRemoteFlavor: state.sshRemoteFlavor,\n          // A blank clears an existing remote-profile mapping."
  ],
  [
    "            <ListRow\n              action={\n                <Input\n                  className={cn('h-8 font-mono', CONTROL_TEXT)}\n                  onChange={event => setState(current => ({ ...current, sshRemoteHermesPath: event.target.value }))}",
    "            <ListRow\n              action={\n                <select\n                  aria-label=\"Target installation\"\n                  className={cn('h-8', CONTROL_TEXT)}\n                  onChange={event =>\n                    setState(current => ({\n                      ...current,\n                      sshRemoteFlavor: event.target.value as GatewaySettingsState['sshRemoteFlavor']\n                    }))\n                  }\n                  value={state.sshRemoteFlavor}\n                >\n                  <option value=\"auto\">Auto-detect (Hermex first)</option>\n                  <option value=\"hermex\">Hermex home (~/.hermex)</option>\n                  <option value=\"hermes\">Hermes home (~/.hermes)</option>\n                </select>\n              }\n              description=\"Choose whether this SSH host runs a Hermex or upstream Hermes installation. Auto prefers ~/.hermex, then ~/.hermes.\"\n              title=\"Target installation\"\n            />\n            <ListRow\n              action={\n                <Input\n                  className={cn('h-8 font-mono', CONTROL_TEXT)}\n                  onChange={event => setState(current => ({ ...current, sshRemoteHermesPath: event.target.value }))}"
  ]
])

apply(path.join(root, 'apps/desktop/src/lib/browser-connection.ts'), [
  [
    "  sshRemoteHermesPath: '',",
    "  sshRemoteHermesPath: '',\n  sshRemoteFlavor: 'auto',"
  ]
])

apply(path.join(root, 'apps/desktop/src/global.d.ts'), [
  [
    "  sshRemoteHermesPath?: string\n  sshRemoteProfile?: string",
    "  sshRemoteHermesPath?: string\n  sshRemoteFlavor?: 'auto' | 'hermes' | 'hermex'\n  sshRemoteProfile?: string"
  ],
  [
    "  remoteHermesPath?: string\n  remoteProfile?: string",
    "  remoteHermesPath?: string\n  remoteFlavor?: 'auto' | 'hermes' | 'hermex'\n  remoteProfile?: string"
  ]
])

// The connection registry editor (Settings → Gateways → Add connection → SSH) is the primary SSH
// setup flow; it needs the same target-installation selector as the classic gateway settings form.
apply(path.join(root, 'apps/desktop/src/app/settings/connections-registry.tsx'), [
  [
    "  remoteHermesPath: string\n  agentExec: boolean",
    "  remoteHermesPath: string\n  remoteFlavor: 'auto' | 'hermes' | 'hermex'\n  agentExec: boolean"
  ],
  [
    "    remoteHermesPath: conn.remoteHermesPath || '',\n    agentExec: Boolean(conn.agentExec),",
    "    remoteHermesPath: conn.remoteHermesPath || '',\n    remoteFlavor: conn.remoteFlavor === 'hermes' || conn.remoteFlavor === 'hermex' ? conn.remoteFlavor : 'auto',\n    agentExec: Boolean(conn.agentExec),"
  ],
  [
    "    remoteHermesPath: '',\n    agentExec: false,",
    "    remoteHermesPath: '',\n    remoteFlavor: 'auto',\n    agentExec: false,"
  ],
  [
    "          payload.remoteHermesPath = editor.remoteHermesPath.trim()\n          payload.agentExec = editor.agentExec",
    "          payload.remoteHermesPath = editor.remoteHermesPath.trim()\n          payload.remoteFlavor = editor.remoteFlavor\n          payload.agentExec = editor.agentExec"
  ]
], 'remoteFlavor')

apply(path.join(root, 'apps/desktop/src/app/settings/connection-editor.tsx'), [
  [
    "          <ListRow\n            action={\n              <Input\n                onChange={e => onEditorChange({ ...editor, remoteHermesPath: e.target.value })}",
    "          <ListRow\n            action={\n              <select\n                aria-label=\"Target installation\"\n                className=\"h-8 rounded-md border border-input bg-background px-2 text-sm\"\n                onChange={e =>\n                  onEditorChange({\n                    ...editor,\n                    remoteFlavor: e.target.value as EditorState['remoteFlavor']\n                  })\n                }\n                value={editor.remoteFlavor}\n              >\n                <option value=\"auto\">Auto-detect (Hermex first)</option>\n                <option value=\"hermex\">Hermex home (~/.hermex)</option>\n                <option value=\"hermes\">Hermes home (~/.hermes)</option>\n              </select>\n            }\n            description=\"Choose whether this SSH host runs a Hermex or upstream Hermes installation. Auto prefers ~/.hermex, then ~/.hermes.\"\n            title=\"Target installation\"\n          />\n          <ListRow\n            action={\n              <Input\n                onChange={e => onEditorChange({ ...editor, remoteHermesPath: e.target.value })}"
  ]
], 'Target installation')

console.log('renderer ssh flavor patch applied:', root)
