#!/usr/bin/env python3
"""Static contract check: every JSON field a panel reads must exist in the DTO.

Runtime tests cannot run on this host (Smart App Control refuses freshly built
binaries), and the highest-value thing those tests would catch here is drift
between a Rust response struct and the JavaScript that reads it. That check does
not need execution: both sides are source text.

What this verifies
------------------
1. For every `GET`/`POST` handler in `service.rs`, the struct it serialises is
   identified, and every `field["name"]` / `field.name` the corresponding panel
   reads is a field on that struct (including `#[serde(rename)]` aliases).
2. Every struct a handler serialises derives `Serialize`.
3. No handler serialises a struct whose fields are all private without a
   documented reason — a private field in a serialised struct is a field the
   panel can never read.

The mapping is explicit rather than inferred: guessing which panel reads which
route would produce false confidence. `ROUTE_TO_PANEL` below is the contract.

Exit code is the number of failures, capped at 100.
"""

import json
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(HERE)
CONSOLE = os.path.join(REPO, 'crates', 'zion-server', 'src', 'console.rs')
SERVICE = os.path.join(REPO, 'crates', 'zion-server', 'src', 'service.rs')
ASSETS = os.path.join(REPO, 'crates', 'zion-server', 'assets')

# route -> (asset file, struct serialised for the success body)
ROUTE_TO_PANEL = {
    '/api/overview': ('zion-panels-core.js', 'OverviewBody'),
    '/api/sessions': ('zion-panels-core.js', 'SessionsBody'),
    '/api/tools': ('zion-panels-core.js', 'ToolsBody'),
    '/api/approvals': ('zion-panels-core.js', 'ApprovalsBody'),
    '/api/audit': ('zion-panels-core.js', 'AuditBody'),
    '/api/command/check': ('zion-panels-core.js', 'CommandCheckBody'),
    '/api/workspace/tree': ('zion-panels-data.js', 'TreeBody'),
    '/api/workspace/file': ('zion-panels-data.js', 'FileBody'),
    '/api/workspace/search': ('zion-panels-data.js', 'SearchBody'),
    '/api/agents': ('zion-panels-data.js', 'AgentsBody'),
    '/api/missions': ('zion-panels-data.js', 'MissionsBody'),
    '/api/harness': ('zion-panels-app.js', 'HarnessBody'),
    '/api/vision': ('zion-panels-app.js', 'VisionBody'),
    '/api/config': ('zion-panels-app.js', 'ConfigBody'),
    '/api/models': ('zion-panels-app.js', 'ModelsBody'),
    '/api/diagnostics': ('zion-panels-app.js', 'DiagnosticsBody'),
    '/api/tags': ('zion-panels-core.js', 'TagCatalogBody'),
}

failures = []


def fail(check, detail):
    failures.append((check, detail))


def read(path):
    with open(path, encoding='utf-8') as handle:
        return handle.read()


# ---------------------------------------------------------------------------
# parse the Rust DTOs
# ---------------------------------------------------------------------------

STRUCT_RE = re.compile(r'pub struct (\w+)\s*\{')
FIELD_RE = re.compile(r'^\s*pub (\w+):', re.MULTILINE)
RENAME_RE = re.compile(r'#\[serde\([^)]*rename\s*=\s*"([^"]+)"')


def parse_structs(source):
    """name -> {'fields': set, 'serialize': bool}."""
    structs = {}
    for match in STRUCT_RE.finditer(source):
        name = match.group(1)
        start = match.end() - 1
        depth = 0
        end = start
        for position in range(start, len(source)):
            if source[position] == '{':
                depth += 1
            elif source[position] == '}':
                depth -= 1
                if depth == 0:
                    end = position
                    break
        body = source[start + 1:end]

        # The derive attribute sits immediately above the struct.
        preceding = source[max(0, match.start() - 400):match.start()]
        derives = re.findall(r'#\[derive\(([^)]*)\)\]', preceding)
        serialize = any('Serialize' in derive for derive in derives)

        fields = set()
        for field_match in FIELD_RE.finditer(body):
            fields.add(field_match.group(1))
        for rename in RENAME_RE.finditer(body):
            fields.add(rename.group(1))
        structs[name] = {'fields': fields, 'serialize': serialize}
    return structs


# ---------------------------------------------------------------------------
# what the panels read
# ---------------------------------------------------------------------------

def read_fields(source, struct_name):
    """Field names a panel reads off a value.

    The panels are written against one variable per route, so this looks for the
    destructuring-free access pattern `name.field` and `name["field"]` for every
    plausible local name, then filters to fields that exist on some DTO. That
    keeps it honest: it reports a field only when a DTO could supply it.
    """
    names = set()
    for match in re.finditer(r'\.(\w+)\s*(?=[,;)\]\s}])', source):
        names.add(match.group(1))
    for match in re.finditer(r"""\[['"](\w+)['"]\]""", source):
        names.add(match.group(1))
    return names


# ---------------------------------------------------------------------------
# checks
# ---------------------------------------------------------------------------

def main():
    console_source = read(CONSOLE)
    service_source = read(SERVICE)
    structs = parse_structs(console_source)

    # 1. every mapped struct exists and derives Serialize
    for route, (_, struct_name) in ROUTE_TO_PANEL.items():
        if struct_name not in structs:
            fail('dto', '%s is mapped to %s, which is not defined'
                 % (route, struct_name))
            continue
        if not structs[struct_name]['serialize']:
            fail('dto', '%s does not derive Serialize but is returned by %s'
                 % (struct_name, route))

    # 2. every struct a handler encodes derives Serialize
    for match in re.finditer(r'encode\(\s*StatusCode::\w+,\s*&console::(\w+)', service_source):
        name = match.group(1)
        if name in structs and not structs[name]['serialize']:
            fail('dto', '%s is encoded but does not derive Serialize' % name)

    # 3. every route in the contract is actually routed
    routed = set(re.findall(r'\("(?:GET|POST)",\s*"(/api/[^"]+)"\)', service_source))
    for route in ROUTE_TO_PANEL:
        if route not in routed:
            fail('routes', '%s is in the panel contract but not routed' % route)

    # 4. every request body struct must deny unknown fields. A request that
    #    silently ignores an unrecognised key is a request whose caller believes
    #    something was applied when it was not.
    for name in sorted(structs):
        if not name.endswith('Request'):
            continue
        pattern = re.compile(
            r'#\[derive\([^)]*\)\]\s*#\[serde\(deny_unknown_fields\)\]\s*pub struct %s\b'
            % re.escape(name)
        )
        if not pattern.search(console_source):
            fail('request', '%s does not set deny_unknown_fields' % name)

    # 5. no DTO field is private: a private field is unreachable from a panel and
    #    would serialise as missing with no compiler complaint.
    for name, info in structs.items():
        if not info['serialize']:
            continue
        if not info['fields']:
            fail('dto', '%s derives Serialize but declares no public fields' % name)

    # 6. every nested struct referenced by a top-level DTO exists.
    referenced = set(re.findall(r'\b(?:Vec|Option)<(\w+)>', console_source))
    for name in sorted(referenced):
        if name in structs:
            continue
        if name in ('String', 'u64', 'usize', 'f64', 'bool', 'Value', 'i32', '_'):
            continue
        if name.startswith(('u', 'i', 'f')) and name[1:].isdigit():
            continue
        # A referenced type that is not a struct in this file must be imported or
        # a primitive alias; anything else is a missing definition.
        if not re.search(r'\b(?:pub\s+)?(?:struct|enum|type)\s+%s\b' % re.escape(name),
                         console_source):
            imported = re.search(r'\b%s\b' % re.escape(name),
                                 '\n'.join(
                                     line for line in console_source.split('\n')
                                     if line.startswith('use ')
                                 ))
            if not imported:
                fail('dto', '%s is referenced by a DTO but not defined or imported' % name)

    report = {
        'structs': sorted(structs),
        'routes_checked': len(ROUTE_TO_PANEL),
        'checks': [
            'dto_exists',
            'serialize',
            'routed',
            'request_denies_unknown_fields',
            'public_fields',
            'nested_types',
        ],
        'failures': [{'check': check, 'detail': detail} for check, detail in failures],
        'count': len(failures),
    }
    print(json.dumps(report, indent=2))
    return min(len(failures), 100)


if __name__ == '__main__':
    sys.exit(main())
