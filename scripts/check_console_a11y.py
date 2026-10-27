#!/usr/bin/env python3
"""Accessibility and CSP checks over the served markup and the console stylesheet.

Node cannot run here, so the browser-side properties that matter most are checked
from source: a control with no accessible name, a click handler on a non-focusable
element, a tablist without roles, a colour used as the only signal.

Checks
------
1. Every `<button>` in the served pages has either text content or aria-label.
2. Every `<input>` has an aria-label, a `<label>` wrapper, or an id a label points at.
3. The console has a `role="tablist"` and each tab carries `role="tab"`.
4. Every interactive class in the stylesheet has a `:focus-visible` rule.
5. `prefers-reduced-motion` covers every keyframe animation the app defines.
6. No `!important` on a colour (it defeats the theme).
7. Every `var(--token)` the stylesheet reads is defined in `:root`.
8. State colour is never the only carrier: each coloured state class also changes
   text, border, or a label (checked structurally by requiring a non-colour
   declaration alongside the colour).

Exit code is the number of failures, capped at 100.
"""

import json
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(HERE)
ASSETS = os.path.join(REPO, 'crates', 'zion-server', 'assets')
CSS = os.path.join(ASSETS, 'zion-console.css')

failures = []


def fail(check, detail):
    failures.append((check, detail))


def read(path):
    with open(path, encoding='utf-8') as handle:
        return handle.read()


# ---------------------------------------------------------------------------
# markup
# ---------------------------------------------------------------------------

BUTTON_RE = re.compile(r'<button\b([^>]*)>(.*?)</button>', re.DOTALL)
INPUT_RE = re.compile(r'<input\b([^>]*)/?>')


def attr(attrs, name):
    match = re.search(r'\b%s\s*=\s*"([^"]*)"' % re.escape(name), attrs)
    return match.group(1) if match else None


def check_markup(name, source):
    for match in BUTTON_RE.finditer(source):
        attrs, body = match.group(1), match.group(2)
        if attr(attrs, 'aria-hidden') == 'true':
            # Not exposed to assistive technology and not in the tab order.
            continue
        text = re.sub(r'<[^>]+>', '', body).strip()
        label = attr(attrs, 'aria-label')
        title = attr(attrs, 'title')
        if not text and not label and not title:
            line = source[:match.start()].count('\n') + 1
            fail('a11y', '%s:%d button has no accessible name' % (name, line))

    for match in INPUT_RE.finditer(source):
        attrs = match.group(1)
        if attr(attrs, 'type') == 'hidden':
            continue
        if attr(attrs, 'aria-label') or attr(attrs, 'aria-labelledby'):
            continue
        if attr(attrs, 'aria-hidden') == 'true':
            continue
        identifier = attr(attrs, 'id')
        if identifier and re.search(r'<label[^>]*for="%s"' % re.escape(identifier), source):
            continue
        # Implicit labelling: the input is inside a <label> element.
        before = source[:match.start()]
        open_labels = before.count('<label')
        close_labels = before.count('</label>')
        if open_labels > close_labels:
            continue
        line = source[:match.start()].count('\n') + 1
        fail('a11y', '%s:%d input has no label' % (name, line))


def check_tabs():
    source = read(os.path.join(ASSETS, 'zion.html'))
    if 'role="tablist"' not in source:
        fail('a11y', 'the console tab strip is not a tablist')
    if 'role="tabpanel"' not in source:
        fail('a11y', 'the pane host is not a tabpanel')
    # The tabs themselves are built at runtime; the builder must set the role.
    builder = read(os.path.join(ASSETS, 'zion-console.js'))
    for required in ["setAttribute('role', 'tab')", "setAttribute('aria-selected'", 'tabIndex']:
        if required not in builder:
            fail('a11y', 'the tab builder is missing %s' % required)


# ---------------------------------------------------------------------------
# stylesheet
# ---------------------------------------------------------------------------

INTERACTIVE = ['.btn', '.tab', '.dockbtn', '.iconbtn', '.pillbtn', '.input',
               '.session-title', '.file-row', '.hit-row', '.orb-choice',
               '.tag-choice', '.tool-schema summary', '.index-preview summary']


def check_focus():
    source = read(CSS)
    for selector in INTERACTIVE:
        pattern = re.escape(selector) + r'[^{]*:focus-visible'
        if not re.search(pattern, source):
            fail('focus', '%s has no :focus-visible rule' % selector)


def check_motion():
    source = read(CSS)
    animations = set(re.findall(r'@keyframes\s+(\w+)', source))
    # Every animation must be inside a block that a reduced-motion query covers.
    reduced = source[source.find('prefers-reduced-motion'):]
    for name in sorted(animations):
        uses = re.findall(r'animation:\s*[^;]*\b%s\b[^;]*;' % re.escape(name), source)
        if not uses:
            continue
        # Find the rule that declares the animation, then require a reduced-motion
        # override for the selector it belongs to.
        for use in uses:
            index = source.find(use)
            block_open = source.rfind('{', 0, index)
            rule_start = source.rfind('}', 0, block_open)
            selector_text = source[rule_start + 1:block_open].strip()
            if not selector_text or selector_text.startswith('@'):
                continue
            first = selector_text.split(',')[0].strip()
            covered = re.search(
                r'@media\s*\(prefers-reduced-motion:\s*reduce\)\s*\{[^@]*%s'
                % re.escape(first),
                source,
            )
            if not covered:
                fail('motion', '%s animates (%s) with no reduced-motion override'
                     % (first, name))
    del reduced


def check_tokens():
    source = read(CSS)
    root_match = re.search(r':root\s*\{(.*?)\}', source, re.DOTALL)
    if not root_match:
        fail('tokens', 'no :root block')
        return
    defined = set(re.findall(r'(--[\w-]+)\s*:', root_match.group(1)))
    used = set(re.findall(r'var\((--[\w-]+)', source))
    for token in sorted(used - defined):
        fail('tokens', '%s is read but not defined in :root' % token)


def check_important():
    source = read(CSS)
    for match in re.finditer(r'([\w-]+)\s*:\s*([^;{}]*!important)', source):
        property_name = match.group(1)
        if property_name.startswith('color') or property_name in (
                'background', 'border-color', 'outline-color'):
            line = source[:match.start()].count('\n') + 1
            fail('important', 'line %d forces %s with !important' % (line, property_name))


def check_state_is_not_colour_only():
    """A state class must change more than its colour.

    Colour alone fails for a colour-blind operator and in a screenshot. Every
    `.state.*` block must also set a border or a background, and the text of the
    state carries the meaning (`state-title` / `state-detail`), which the panels
    always populate.
    """
    source = read(CSS)
    for match in re.finditer(r'\.state\.(\w+)\s*\{([^}]*)\}', source):
        kind, body = match.group(1), match.group(2)
        if 'color' not in body:
            continue
        if 'border' not in body and 'background' not in body:
            fail('state', '.state.%s relies on colour alone' % kind)


# ---------------------------------------------------------------------------
# the orb page must not regress
# ---------------------------------------------------------------------------

def check_orb_page():
    source = read(os.path.join(ASSETS, 'orb.html'))
    for required in ['id="c"', 'id="msgs"', 'id="ci"', 'id="cs"', 'AgentOrb']:
        if required not in source:
            fail('orb', 'orb.html lost %s' % required)
    # The engine itself is the verbatim reference: it must not have been edited to
    # remove its own API surface.
    engine = read(os.path.join(ASSETS, 'orb-core.js'))
    for required in ['setVariant', 'setState', 'setVolume', 'connectAudioNode',
                     'getStatus', 'onSend']:
        if required not in engine:
            fail('orb', 'orb-core.js lost %s' % required)
    # And the app must not reintroduce manual state cycling on top of it.
    app = read(os.path.join(ASSETS, 'zion-app.js'))
    for forbidden in ['setState(ST[', 'speakDemo(', 'cycleStates']:
        if forbidden in app:
            fail('orb', 'zion-app.js reintroduces manual state control: %s' % forbidden)


def main():
    for name in sorted(os.listdir(ASSETS)):
        if name.endswith('.html'):
            check_markup(name, read(os.path.join(ASSETS, name)))

    check_tabs()
    check_focus()
    check_motion()
    check_tokens()
    check_important()
    check_state_is_not_colour_only()
    check_orb_page()

    report = {
        'checks': [
            'accessible_names',
            'tablist_roles',
            'focus_visible',
            'reduced_motion',
            'tokens_defined',
            'no_colour_important',
            'state_not_colour_only',
            'orb_intact',
        ],
        'failures': [{'check': check, 'detail': detail} for check, detail in failures],
        'count': len(failures),
    }
    print(json.dumps(report, indent=2))
    return min(len(failures), 100)


if __name__ == '__main__':
    sys.exit(main())
