"""Run the workflow's release shell against local recording API stubs (no network)."""
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import textwrap
from typing import Any
import unittest

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = (ROOT / '.github/workflows/linux-amd64.yml').read_text()
TAG = 'v0.1.1'
SHA = 'a' * 40
NAMES = ['soulsteads-harness-0.1.1-linux-amd64.tar.gz',
         'soulsteads-harness_0.1.1_amd64.deb', 'SHA256SUMS']


def step(name):
    section = WORKFLOW.split(f'      - name: {name}\n', 1)[1]
    match = re.search(r'^        run: \|\n((?:^          .*\n|^\n)+)', section, re.M)
    assert match is not None, name
    return textwrap.dedent(match[1])


STUB = r'''import hashlib, json, os, pathlib, sys
from urllib.parse import urlparse, parse_qs
state_path = pathlib.Path(os.environ['STATE'])
s = json.loads(state_path.read_text())
args = sys.argv[1:]
prefix = 'repos/fixture/harness/'
exe = args.pop(0)
if exe == 'gh':
    endpoint = args[-1]
    routes = {
        prefix + 'git/ref/tags/v0.1.1': {'object': {'type': 'tag', 'sha': 'b'*40}},
        prefix + 'git/tags/' + 'b'*40: {'object': {'type': 'commit', 'sha': s['sha']}},
        prefix + 'releases/123': s['release'],
        prefix + 'releases/123/assets?per_page=100': [s['assets']],
    }
    print(json.dumps(routes[endpoint]))
else:
    url = urlparse(args[-1])
    assert url.scheme == 'https' and url.netloc == 'uploads.github.com'
    assert url.path == '/' + prefix + 'releases/123/assets'
    name, = parse_qs(url.query)['name']
    assert args[args.index('--data-binary') + 1] == '@' + name
    s['uploads'].append(name)
    asset = dict(id=len(s['uploads']) + 100, name=name, state='uploaded',
                 digest='sha256:' + hashlib.sha256(pathlib.Path(name).read_bytes()).hexdigest())
    s['assets'].append(asset)
    state_path.write_text(json.dumps(s))
    print(json.dumps(asset))
'''


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


class ReleaseAssets(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.dist = self.root / 'dist'
        self.dist.mkdir()
        for name in NAMES[:2]:
            (self.dist / name).write_text(name)
        (self.dist / NAMES[2]).write_text(''.join(f'{sha(self.dist / n)}  {n}\n' for n in NAMES[:2]))
        for executable in ('gh', 'curl'):
            target = self.root / executable
            target.write_text(f'#!/usr/bin/env bash\nexec {shlex.quote(sys.executable)} -c {shlex.quote(STUB)} {executable} "$@"\n')
            target.chmod(0o755)
        self.state = self.root / 'state.json'
        self.fixture: dict[str, Any] = dict(
            sha=SHA, release=dict(id=123, draft=True, tag_name=TAG, target_commitish=SHA), assets=[], uploads=[])
        self.env = dict(os.environ, PATH=f'{self.root}:{os.environ["PATH"]}', STATE=str(self.state),
                        GH_TOKEN='fixture-token', RELEASE_ID='123', GITHUB_REF_NAME=TAG,
                        GITHUB_SHA=SHA, GITHUB_REPOSITORY='fixture/harness')

    def attach(self):
        self.state.write_text(json.dumps(self.fixture))
        result = subprocess.run(['bash', '-c', step('Attach verified assets to the matching draft')],
                                cwd=self.dist, env=self.env, capture_output=True, text=True, timeout=20)
        self.fixture = json.loads(self.state.read_text())
        return result

    def test_attaches_exactly_three_assets_then_retry_is_noop(self):
        for _ in range(2):
            result = self.attach()
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
            self.assertEqual(self.fixture['uploads'], NAMES)

    def test_valid_checksums_do_not_admit_an_extra_file(self):
        (self.dist / 'unexpected.txt').write_text('extra')
        self.assert_rejected()

    def test_checksum_mismatch_rejects_all_uploads(self):
        (self.dist / NAMES[0]).write_text('corrupt')
        self.assert_rejected()

    def test_non_draft_or_wrong_target_rejects_all_uploads(self):
        for key, bad in [('draft', False), ('tag_name', 'v0.1.2'), ('target_commitish', 'c'*40)]:
            with self.subTest(key=key):
                original = self.fixture['release'][key]
                self.fixture['release'][key] = bad
                self.assert_rejected()
                self.fixture['release'][key] = original
        self.fixture['sha'] = 'c'*40
        self.assert_rejected()

    def test_conflicting_existing_asset_rejects_even_missing_earlier_assets(self):
        self.fixture['assets'].append(dict(id=42, name=NAMES[1], state='uploaded', digest='sha256:wrong'))
        self.assert_rejected()

    def assert_rejected(self):
        result = self.attach()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.fixture['uploads'], [])

    def test_build_gate_rejects_missing_and_outdated_notice_review(self):
        manifest = self.root / 'Cargo.toml'
        manifest.write_text('[package]\nversion = "0.1.1"\n')
        lock = self.root / 'Cargo.lock'
        lock.write_text('locked dependency fixture\n')
        (self.root / 'NOTICE').write_text('project notice fixture\n')
        cmd = ['git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid']
        for args in (['init', '-q'], ['add', 'Cargo.toml', 'Cargo.lock', 'NOTICE'], ['commit', '-qm', 'Fixture']):
            subprocess.run(cmd + args, cwd=self.root, check=True)
        head = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=self.root, text=True).strip()
        env = dict(self.env, GITHUB_SHA=head, GITHUB_REF=f'refs/tags/{TAG}')

        def run_gate(**overrides):
            return subprocess.run(['bash', '-c', step('Check release inputs and reviewed notice bundle')],
                                  cwd=self.root, env=env | overrides, capture_output=True, text=True, timeout=10)

        missing = run_gate()
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn('reviewed third-party notices', missing.stderr)
        notices = self.root / 'THIRD-PARTY-NOTICES'
        notices.write_text('synthetic notices for offline testing only\n')
        (self.root / 'THIRD-PARTY-NOTICES.sha256').write_text(''.join(
            f'{sha(p)}  {p.name}\n' for p in (manifest, lock, notices)))
        self.assertNotEqual(run_gate().returncode, 0, 'uncommitted notices must not pass')
        subprocess.run(cmd + ['add', notices.name, 'THIRD-PARTY-NOTICES.sha256'], cwd=self.root, check=True)
        subprocess.run(cmd + ['commit', '-qm', 'Reviewed fixture'], cwd=self.root, check=True)
        env['GITHUB_SHA'] = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=self.root, text=True).strip()
        result = run_gate()
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        self.assertNotEqual(run_gate(GITHUB_REF='refs/heads/main').returncode, 0)
        self.assertNotEqual(run_gate(GITHUB_REF='refs/tags/v0.1.2', GITHUB_REF_NAME='v0.1.2').returncode, 0)
        lock.write_text('changed lockfile\n')
        self.assertNotEqual(run_gate().returncode, 0)


if __name__ == '__main__':
    unittest.main()
