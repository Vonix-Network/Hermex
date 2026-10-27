"""Negative test for scripts/check_console_assets.py.

A checker that passes is only worth something if it fails on the thing it claims
to detect. This script copies the asset tree into a scratch directory, injects
one failure per check class, and requires the checker to report that class.

Run from the repository root:
    python scripts/test_console_assets_checker.py
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(HERE)
CHECKER = os.path.join(HERE, 'check_console_assets.py')
SERVICE = os.path.join(REPO, 'crates', 'zion-server', 'src', 'service.rs')
ASSETS = os.path.join(REPO, 'crates', 'zion-server', 'assets')


def run_checker(probe_root):
    """Run the checker against `probe_root` by rewriting its two path constants."""
    source = open(CHECKER, encoding='utf-8').read()
    source = source.replace(
        "ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))",
        'ROOT = %r' % probe_root,
    )
    source = source.replace(
        "SERVICE = os.path.join(ROOT, 'crates', 'zion-server', 'src', 'service.rs')",
        'SERVICE = %r' % SERVICE,
    )
    path = os.path.join(probe_root, 'probe_checker.py')
    with open(path, 'w', encoding='utf-8') as handle:
        handle.write(source)
    result = subprocess.run([sys.executable, path], capture_output=True, text=True)
    if not result.stdout.strip():
        raise RuntimeError('checker produced no output: %s' % result.stderr)
    return json.loads(result.stdout)


CASES = {
    'balance': ('zion-ui.js', '\nfunction broken() { if (true) { }\n'),
    'forbidden': ('zion-ui.js', '\ndocument.body.innerHTML = x;\n'),
    'members': ('zion-ui.js', '\nZionUi.notAThing(1);\n'),
    'secrets': ('zion-ui.js', '\nvar k = "sk-abcdefghijklmnop";\n'),
    'routes': ('zion-ui.js', '\nfetch("/api/nope");\n'),
}


def main():
    scratch = tempfile.mkdtemp(prefix='zion_asset_probe_')
    try:
        probe_assets = os.path.join(scratch, 'crates', 'zion-server', 'assets')
        os.makedirs(os.path.dirname(probe_assets), exist_ok=True)
        shutil.copytree(ASSETS, probe_assets)

        baseline = run_checker(scratch)
        if baseline['count'] != 0:
            print('FAIL baseline is not clean:', baseline['failures'])
            return 1
        print('PASS baseline clean over %d js files' % len(baseline['checked_js']))

        failures = 0
        for expected, (filename, addition) in CASES.items():
            path = os.path.join(probe_assets, filename)
            original = open(path, encoding='utf-8').read()
            with open(path, 'w', encoding='utf-8') as handle:
                handle.write(original + addition)
            report = run_checker(scratch)
            kinds = {entry['check'] for entry in report['failures']}
            if expected in kinds:
                print('PASS checker catches %s' % expected)
            else:
                print('FAIL checker missed %s (saw %s)' % (expected, sorted(kinds)))
                failures += 1
            with open(path, 'w', encoding='utf-8') as handle:
                handle.write(original)

        # An asset the server serves but that does not exist on disk.
        missing = os.path.join(probe_assets, 'zion-api.js')
        os.remove(missing)
        report = run_checker(scratch)
        kinds = {entry['check'] for entry in report['failures']}
        if 'assets' in kinds:
            print('PASS checker catches a missing served asset')
        else:
            print('FAIL checker missed a missing served asset (saw %s)' % sorted(kinds))
            failures += 1
        return failures
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == '__main__':
    sys.exit(main())
