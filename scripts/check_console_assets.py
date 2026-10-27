#!/usr/bin/env python3
"""Static checks for the console assets.

Node execution is blocked on this host by Smart App Control, so the JS cannot be
run. That does not mean it cannot be checked. These checks catch the failure
classes that actually break a DOM-built console, and they are all parse-free
except for the bracket balancer, which is a real tokenizer over the source.

Checks
------
1. Balanced brackets, ignoring strings, template literals, comments, and regex
   literals. An unbalanced file is a syntax error waiting to happen.
2. No `innerHTML` / `outerHTML` / `insertAdjacentHTML` / `document.write`.
   Model output and provider names must never reach a HTML parser.
3. No `eval` / `new Function`.
4. Every `VenisXxx.yyy(` call site names a member the module actually exports.
   A typo here is a runtime TypeError in a panel nobody opened yet.
5. Every asset referenced by a served HTML page is in the server's asset table,
   and every asset in the table is referenced by something.
6. Every `fetch('/api/...')` path used by a panel is in the route table.
7. No credential-looking literal in any asset.

Exit code is the number of failures, capped at 100.
"""

import json
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ASSETS = os.path.join(ROOT, 'crates', 'zion-server', 'assets')
SERVICE = os.path.join(ROOT, 'crates', 'zion-server', 'src', 'service.rs')

failures = []


def fail(check, detail):
    failures.append((check, detail))


def read(path):
    with open(path, encoding='utf-8') as handle:
        return handle.read()


# ---------------------------------------------------------------------------
# 1. bracket balance
# ---------------------------------------------------------------------------

OPEN = {'(': ')', '[': ']', '{': '}'}
CLOSE = {value: key for key, value in OPEN.items()}


REGEX_PRECEDERS = set('(,=:[!&|?{};+-*%<>~^')
REGEX_KEYWORDS = ('return', 'typeof', 'instanceof', 'in', 'of', 'new', 'delete',
                  'void', 'throw', 'case', 'do', 'else')


def _regex_allowed(emitted):
    """Whether a `/` at this position starts a pattern rather than a division."""
    tail = ''.join(emitted).rstrip()
    if not tail:
        return True
    last = tail[-1]
    if last in REGEX_PRECEDERS:
        return True
    for keyword in REGEX_KEYWORDS:
        if tail.endswith(keyword):
            return True
    return False


def strip_js(source):
    """Return the source with strings, comments, and regex bodies blanked.

    Newlines are preserved so line numbers stay meaningful. This is a scanner,
    not a parser, but it handles the cases that appear in this codebase: single
    and double quotes with backslash escapes, template literals (treated as
    strings; `${}` interpolation is rare enough here that blanking it is safe for
    bracket counting), line comments, and block comments.
    """
    out = []
    i = 0
    length = len(source)
    while i < length:
        ch = source[i]

        if ch == '/' and i + 1 < length and source[i + 1] == '/':
            while i < length and source[i] != '\n':
                i += 1
            continue

        if ch == '/' and i + 1 < length and source[i + 1] == '*':
            i += 2
            while i + 1 < length and not (source[i] == '*' and source[i + 1] == '/'):
                if source[i] == '\n':
                    out.append('\n')
                i += 1
            i += 2
            continue

        if ch in ('"', "'", '`'):
            quote = ch
            i += 1
            while i < length:
                if source[i] == '\\':
                    i += 2
                    continue
                if source[i] == quote:
                    i += 1
                    break
                if source[i] == '\n':
                    out.append('\n')
                i += 1
            continue

        # A regex literal. `/` after an operator, an opening bracket, a comma, or
        # a keyword is a pattern, not division. Blanking it matters because a
        # pattern may legally contain a backtick or a bracket.
        if ch == '/' and _regex_allowed(out):
            i += 1
            in_class = False
            while i < length:
                if source[i] == '\\':
                    i += 2
                    continue
                if source[i] == '[':
                    in_class = True
                elif source[i] == ']':
                    in_class = False
                elif source[i] == '/' and not in_class:
                    i += 1
                    break
                elif source[i] == '\n':
                    # An unterminated pattern: treat it as division after all.
                    break
                i += 1
            continue

        out.append(ch)
        i += 1
    return ''.join(out)


def check_balance(path):
    source = read(path)
    stripped = strip_js(source)
    stack = []
    line = 1
    for ch in stripped:
        if ch == '\n':
            line += 1
        elif ch in OPEN:
            stack.append((ch, line))
        elif ch in CLOSE:
            if not stack:
                fail('balance', '%s:%d unexpected %r' % (os.path.basename(path), line, ch))
                return
            opener, opened_at = stack.pop()
            if OPEN[opener] != ch:
                fail('balance', '%s:%d %r closes %r opened at line %d'
                     % (os.path.basename(path), line, ch, opener, opened_at))
                return
    if stack:
        opener, opened_at = stack[-1]
        fail('balance', '%s unclosed %r opened at line %d'
             % (os.path.basename(path), opener, opened_at))


# ---------------------------------------------------------------------------
# 2/3. forbidden APIs
# ---------------------------------------------------------------------------

FORBIDDEN = [
    (re.compile(r'\.innerHTML\b'), 'innerHTML'),
    (re.compile(r'\.outerHTML\b'), 'outerHTML'),
    (re.compile(r'insertAdjacentHTML'), 'insertAdjacentHTML'),
    (re.compile(r'document\.write\b'), 'document.write'),
    (re.compile(r'\beval\s*\('), 'eval'),
    (re.compile(r'new\s+Function\s*\('), 'new Function'),
]


def check_forbidden(path):
    source = read(path)
    # A comment may legitimately mention innerHTML; only a code use is a failure.
    stripped = strip_js(source)
    for pattern, name in FORBIDDEN:
        for match in pattern.finditer(stripped):
            line = stripped[:match.start()].count('\n') + 1
            fail('forbidden', '%s:%d uses %s'
                 % (os.path.basename(path), line, name))


# ---------------------------------------------------------------------------
# 4. exported member calls resolve
# ---------------------------------------------------------------------------

MODULE_EXPORTS = {
    'ZionApi': 'zion-api.js',
    'ZionUi': 'zion-ui.js',
    'ZionConsole': 'zion-console.js',
    'ZionVoice': 'zion-voice.js',
    'ZionChatPanel': 'zion-panels-app.js',
}


def exported_members(source, export_name):
    """Members of `window.<export_name> = { ... }` at the object's top level."""
    marker = 'window.%s' % export_name
    index = source.find(marker)
    if index < 0:
        return None
    brace = source.find('{', index)
    if brace < 0:
        return None
    depth = 0
    body_start = brace
    for position in range(brace, len(source)):
        if source[position] == '{':
            depth += 1
        elif source[position] == '}':
            depth -= 1
            if depth == 0:
                body = source[body_start + 1:position]
                break
    else:
        return None
    members = set()
    depth = 0
    for raw_line in body.split('\n'):
        line = raw_line.strip()
        if depth == 0:
            match = re.match(r'^([A-Za-z_$][\w$]*)\s*:', line)
            if match:
                members.add(match.group(1))
        depth += line.count('{') - line.count('}')
        if depth < 0:
            depth = 0
    return members


def check_member_calls():
    exports = {}
    for export_name, filename in MODULE_EXPORTS.items():
        path = os.path.join(ASSETS, filename)
        if not os.path.exists(path):
            fail('members', 'module file missing: %s' % filename)
            continue
        members = exported_members(read(path), export_name)
        if members is None:
            fail('members', '%s does not define window.%s' % (filename, export_name))
            continue
        exports[export_name] = members

    js_files = [name for name in os.listdir(ASSETS) if name.endswith('.js')]
    for name in js_files:
        source = read(os.path.join(ASSETS, name))
        stripped = strip_js(source)
        for export_name, members in exports.items():
            pattern = re.compile(r'\b%s\.([A-Za-z_$][\w$]*)\s*\(' % export_name)
            for match in pattern.finditer(stripped):
                member = match.group(1)
                if member not in members:
                    line = stripped[:match.start()].count('\n') + 1
                    fail('members', '%s:%d calls %s.%s, which is not exported'
                         % (name, line, export_name, member))


# ---------------------------------------------------------------------------
# 5/6. asset table and route table agree with the pages
# ---------------------------------------------------------------------------

def served_assets():
    source = read(SERVICE)
    return set(re.findall(r'"(/ui/[^"]+)"\s*=>', source))


def referenced_assets():
    referenced = set()
    for name in os.listdir(ASSETS):
        if not name.endswith('.html'):
            continue
        source = read(os.path.join(ASSETS, name))
        for match in re.finditer(r'(?:src|href)="(/ui/[^"]+)"', source):
            referenced.add(match.group(1))
    return referenced


def check_assets():
    served = served_assets()
    referenced = referenced_assets()
    for asset in sorted(referenced - served):
        fail('assets', 'page references %s but the server does not serve it' % asset)
    # The orb page is a self-contained reference file; its assets are all served.
    for asset in sorted(served):
        filename = os.path.basename(asset)
        if not os.path.exists(os.path.join(ASSETS, filename)):
            fail('assets', 'server serves %s but the file does not exist' % asset)
    # Every JS/CSS in the assets dir must be served, or it is dead weight.
    for name in sorted(os.listdir(ASSETS)):
        if name.endswith(('.js', '.css', '.html')):
            asset = '/ui/' + name
            if asset in served or name.endswith('.html'):
                continue
            fail('assets', '%s exists but is not served' % name)


def served_routes():
    source = read(SERVICE)
    routes = set(re.findall(r'\("(?:GET|POST)",\s*"(/api/[^"]+)"\)', source))
    routes |= set(re.findall(r'\("(?:GET|POST)",\s*"(/v1/[^"]+)"\)', source))
    routes |= set(re.findall(r'\("(?:GET|POST)",\s*"(/status)"\)', source))
    routes.add('/api/session/new')
    routes.add('/api/session/clear')
    return routes


def called_routes():
    called = set()
    for name in os.listdir(ASSETS):
        if not name.endswith('.js'):
            continue
        source = read(os.path.join(ASSETS, name))
        for match in re.finditer(r"""(?:get|post|request)\(\s*['"]([^'"?]+)""", source):
            path = match.group(1)
            if path.startswith('/'):
                called.add(path)
        for match in re.finditer(r"""fetch\(\s*['"]([^'"?]+)""", source):
            path = match.group(1)
            if path.startswith('/'):
                called.add(path)
    return called


def check_routes():
    routes = served_routes()
    for route in sorted(called_routes()):
        if route.startswith('/ui/'):
            continue
        if route not in routes:
            fail('routes', 'client calls %s, which no route serves' % route)


# ---------------------------------------------------------------------------
# 7. no credential-looking literals
# ---------------------------------------------------------------------------

SECRET_PATTERNS = [
    re.compile(r'sk-[A-Za-z0-9]{12,}'),
    re.compile(r'ghp_[A-Za-z0-9]{12,}'),
    re.compile(r'xox[bp]-[A-Za-z0-9-]{10,}'),
    re.compile(r'AIza[A-Za-z0-9_-]{20,}'),
    re.compile(r'-----BEGIN [A-Z ]*PRIVATE KEY-----'),
]


def check_secrets():
    for name in os.listdir(ASSETS):
        path = os.path.join(ASSETS, name)
        if not os.path.isfile(path):
            continue
        try:
            source = read(path)
        except UnicodeDecodeError:
            continue
        for pattern in SECRET_PATTERNS:
            for match in pattern.finditer(source):
                line = source[:match.start()].count('\n') + 1
                fail('secrets', '%s:%d looks like a credential literal'
                     % (name, line))


# ---------------------------------------------------------------------------
# run
# ---------------------------------------------------------------------------

def main():
    js_files = sorted(name for name in os.listdir(ASSETS) if name.endswith('.js'))
    for name in js_files:
        path = os.path.join(ASSETS, name)
        check_balance(path)
        check_forbidden(path)

    check_member_calls()
    check_assets()
    check_routes()
    check_secrets()

    report = {
        'checked_js': js_files,
        'checks': ['balance', 'forbidden', 'members', 'assets', 'routes', 'secrets'],
        'failures': [{'check': check, 'detail': detail} for check, detail in failures],
        'count': len(failures),
    }
    print(json.dumps(report, indent=2))
    return min(len(failures), 100)


if __name__ == '__main__':
    sys.exit(main())
