"""Negative test for scripts/check_dto_contract.py.

Same rule as the asset checker: a checker that only ever passes proves nothing.
This injects one violation per check class and requires the checker to report it.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(HERE)
CHECKER = os.path.join(HERE, 'check_dto_contract.py')
CONSOLE = os.path.join(REPO, 'crates', 'zion-server', 'src', 'console.rs')
SERVICE = os.path.join(REPO, 'crates', 'zion-server', 'src', 'service.rs')


def run_checker(probe_root, console_path, service_path):
    source = open(CHECKER, encoding='utf-8').read()
    source = source.replace(
        "HERE = os.path.dirname(os.path.abspath(__file__))",
        'HERE = %r' % HERE,
    )
    source = source.replace(
        "REPO = os.path.dirname(HERE)",
        'REPO = %r' % probe_root,
    )
    source = source.replace(
        "CONSOLE = os.path.join(REPO, 'crates', 'zion-server', 'src', 'console.rs')",
        'CONSOLE = %r' % console_path,
    )
    source = source.replace(
        "SERVICE = os.path.join(REPO, 'crates', 'zion-server', 'src', 'service.rs')",
        'SERVICE = %r' % service_path,
    )
    path = os.path.join(probe_root, 'probe_dto.py')
    with open(path, 'w', encoding='utf-8') as handle:
        handle.write(source)
    result = subprocess.run([sys.executable, path], capture_output=True, text=True)
    if not result.stdout.strip():
        raise RuntimeError('checker produced no output: %s' % result.stderr)
    return json.loads(result.stdout)


def main():
    scratch = tempfile.mkdtemp(prefix='zion_dto_probe_')
    try:
        console_copy = os.path.join(scratch, 'console.rs')
        service_copy = os.path.join(scratch, 'service.rs')
        shutil.copyfile(CONSOLE, console_copy)
        shutil.copyfile(SERVICE, service_copy)

        baseline = run_checker(scratch, console_copy, service_copy)
        if baseline['count'] != 0:
            print('FAIL baseline is not clean:', baseline['failures'])
            return 1
        print('PASS baseline clean over %d structs' % len(baseline['structs']))

        failures = 0

        def probe(name, mutate, expected_check):
            nonlocal failures
            original = open(console_copy, encoding='utf-8').read()
            with open(console_copy, 'w', encoding='utf-8') as handle:
                handle.write(mutate(original))
            report = run_checker(scratch, console_copy, service_copy)
            kinds = {entry['check'] for entry in report['failures']}
            if expected_check in kinds:
                print('PASS checker catches %s' % name)
            else:
                print('FAIL checker missed %s (saw %s)' % (name, sorted(kinds)))
                failures += 1
            with open(console_copy, 'w', encoding='utf-8') as handle:
                handle.write(original)

        # A response DTO that loses its Serialize derive.
        def drop_serialize(source):
            marker = '#[derive(Debug, Clone, Serialize, PartialEq, Eq)]\npub struct TreeBody'
            return source.replace(marker, '#[derive(Debug, Clone, PartialEq, Eq)]\npub struct TreeBody')

        probe('a response DTO without Serialize', drop_serialize, 'dto')

        # A request DTO that stops denying unknown fields.
        def drop_deny(source):
            return source.replace(
                '#[serde(deny_unknown_fields)]\npub struct RenameRequest',
                'pub struct RenameRequest',
            )

        probe('a request DTO without deny_unknown_fields', drop_deny, 'request')

        # A route in the contract that the router no longer serves.
        original_service = open(service_copy, encoding='utf-8').read()
        with open(service_copy, 'w', encoding='utf-8') as handle:
            handle.write(original_service.replace(
                '("/GET", "/api/vision")', '("GET", "/api/vision-removed")'
            ).replace('("GET", "/api/vision")', '("GET", "/api/vision-removed")'))
        report = run_checker(scratch, console_copy, service_copy)
        kinds = {entry['check'] for entry in report['failures']}
        if 'routes' in kinds:
            print('PASS checker catches an unrouted contract entry')
        else:
            print('FAIL checker missed an unrouted contract entry (saw %s)' % sorted(kinds))
            failures += 1
        with open(service_copy, 'w', encoding='utf-8') as handle:
            handle.write(original_service)

        return failures
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == '__main__':
    sys.exit(main())
