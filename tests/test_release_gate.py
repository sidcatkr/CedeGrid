"""Release failures must stop before uploads; tests never contact a registry."""
from __future__ import annotations
import contextlib
import copy
import hashlib
import io
import json
from pathlib import Path
import re
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile

REPOSITORY = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPOSITORY / 'tools'))
import build_packages
import release_manifest as release
import release_version
import update_homebrew_tap as tap

V = release.VERSION


def tar(path, files):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(path, 'w:gz') as archive:
        for name, data in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            archive.addfile(info, io.BytesIO(data))


def deb(path, files):
    """A Debian package: an ar archive holding debian-binary, control and an xz data archive."""
    def xz(members):
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode='w:xz') as archive:
            for name, data in members.items():
                info = tarfile.TarInfo(name)
                info.size = len(data)
                archive.addfile(info, io.BytesIO(data))
        return buffer.getvalue()
    parts = [('debian-binary', b'2.0\n'), ('control.tar.xz', xz({'./control': b'Package: x\n'})),
             ('data.tar.xz', xz(files))]
    out = bytearray(b'!<arch>\n')
    for name, body in parts:
        out += (name + '/').ljust(16).encode() + b'0'.ljust(12) + b'0'.ljust(6) + b'0'.ljust(6)
        out += b'100644'.ljust(8) + str(len(body)).ljust(10).encode() + b'`\n' + body
        if len(body) % 2:
            out += b'\n'
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(bytes(out))


class CandidateFixture(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix='cedegrid-release-test-')
        self.base = Path(self.directory.name)
        self.root, self.source = self.base / 'packages', self.base / 'source'
        self.root.mkdir(); self.source.mkdir()
        (self.source / 'source.txt').write_text('candidate source\n')
        self.context = contextlib.ExitStack()
        self.context.enter_context(patch.object(release, 'ROOT', self.source))
        self.context.enter_context(patch.object(release, 'source_names', return_value={'source.txt'}))
        self.context.enter_context(patch.object(release, 'current_commit', return_value='a' * 40))
        native = {}
        for target in sorted(release.NATIVE):
            binary = ('native original ' + target).encode()
            executable = 'cedegrid.exe' if target == 'win32-x64' else 'cedegrid'
            native[target] = {'sha256': hashlib.sha256(binary).hexdigest(), 'size': len(binary)}
            standalone = self.root / release.standalone(target)
            member = 'cedegrid-' + V + '-' + target + '/' + executable
            if target == 'win32-x64':
                standalone.parent.mkdir(exist_ok=True)
                with zipfile.ZipFile(standalone, 'w') as archive:
                    archive.writestr(member, binary)
            else:
                tar(standalone, {member: binary})
            if target in release.DEB_ARCH:
                arch = release.DEB_ARCH[target]
                deb(self.root / ('deb/cedegrid_' + V + '_' + arch + '.deb'), {'./usr/bin/cedegrid': binary})
                deb(self.root / ('deb/cedegrid-system_' + V + '_' + arch + '.deb'),
                    {'./lib/systemd/system/cedegrid-broker.service': b'[Unit]\n'})
        tar(self.root / ('npm/cedegrid-' + V + '.tgz'),
            {'package/package.json': json.dumps({'name': 'cedegrid', 'version': V}).encode()})
        (self.root / 'pypi').mkdir()
        for name in release.sdk_files():
            if name.startswith('pypi/'):
                (self.root / name).write_bytes(('original ' + name).encode())
        (self.root / 'install').mkdir()
        (self.root / release.INSTALL_SCRIPT).write_text('#!/bin/sh\nversion=${CEDEGRID_VERSION:-' + V + '}\n')
        (self.root / 'homebrew').mkdir()
        (self.root / release.HOMEBREW_FORMULA).write_text(build_packages.homebrew_formula(
            V, {target: release.digest(self.root / release.standalone(target)) for target in build_packages.HOMEBREW_TARGETS}))
        tar(self.root / release.source_archive(), {'CedeGrid/source.txt': b'candidate source\n'})
        artifacts = [{'path': name, 'sha256': release.digest(self.root / name), 'size': (self.root / name).stat().st_size}
                     for name in sorted(release.expected() | {release.source_archive()})]
        self.manifest = {'version': V, 'artifacts': artifacts, 'native_inputs': native,
                         'missing_native_targets': []}
        self.write_manifest()
        source = release.source_snapshot()
        (self.root / 'source-snapshot.json').write_text(json.dumps(source))
        (self.root / 'SHA256SUMS').write_text(release.checksums(artifacts))
        evidence = self.root / 'evidence' / 'qualification.json'
        evidence.parent.mkdir(); evidence.write_text('{"status":"PASS"}\n')
        hashes = sorted({item['sha256'] for item in artifacts} | {item['sha256'] for item in native.values()})
        self.gates = {'target_release': V, 'stable_readiness': True,
                      'candidate': {key: source[key] for key in ('source_commit', 'source_sha256')},
                      'required_gates': [{'id': name, 'status': 'PASS', 'source_commit': source['source_commit'],
                                         'source_sha256': source['source_sha256'], 'artifact_sha256': hashes,
                                         'evidence': [{'path': 'evidence/qualification.json', 'sha256': release.digest(evidence)}]}
                                        for name in sorted(release.REQUIRED)]}
        self.gates['candidate']['artifacts'] = copy.deepcopy(artifacts)

    def write_manifest(self):
        (self.root / 'manifest.json').write_text(json.dumps(self.manifest))

    def tearDown(self):
        self.context.close()
        self.directory.cleanup()

    def validate(self):
        return release.validate(self.root, self.gates, require_stable=True)

    def gate(self, gate_id):
        return next(row for row in self.gates['required_gates'] if row['id'] == gate_id)


class ReleaseGateTests(CandidateFixture):
    def test_complete_coherent_candidate_passes(self):
        self.assertTrue(self.validate()['stable_readiness'])

    def test_missing_gate_rejected(self):
        self.gates['required_gates'].pop()
        with self.assertRaisesRegex(ValueError, 'complete fixed'):
            self.validate()

    def test_artifact_changed_after_manifest_rejected(self):
        (self.root / ('pypi/cedegrid-' + V + '-py3-none-any.whl')).write_bytes(b'different bytes')
        with self.assertRaisesRegex(ValueError, 'artifact hash or size'):
            self.validate()

    def test_platform_gate_cannot_substitute_sdk_hash(self):
        gate = self.gate('PLATFORM-LINUX-X64')
        gate['artifact_sha256'] = [release.digest(self.root / ('npm/cedegrid-' + V + '.tgz'))]
        with self.assertRaises(ValueError):
            self.validate()

    def test_gate_source_commit_and_hash_must_match_snapshot(self):
        for field in ('source_commit', 'source_sha256'):
            with self.subTest(field=field):
                gates = copy.deepcopy(self.gates)
                gates['required_gates'][0][field] = 'b' * (40 if field == 'source_commit' else 64)
                with self.assertRaises(ValueError):
                    release.validate(self.root, gates, require_stable=True)

    def test_source_snapshot_cannot_omit_a_source_file(self):
        path = self.root / 'source-snapshot.json'
        source = json.loads(path.read_text()); source['files'] = {}
        path.write_text(json.dumps(source))
        with self.assertRaisesRegex(ValueError, 'exact export allowlist'):
            self.validate()

    def test_current_source_bytes_must_match_snapshot(self):
        (self.source / 'source.txt').write_text('changed implementation')
        with self.assertRaisesRegex(ValueError, 'source snapshot file hash'):
            self.validate()

    def test_evidence_is_a_hashed_original_file(self):
        (self.root / 'evidence/qualification.json').write_text('{"status":"FAIL"}')
        with self.assertRaisesRegex(ValueError, 'evidence hash mismatch'):
            self.validate()

    def test_unstructured_evidence_does_not_qualify(self):
        self.gates['required_gates'][0]['evidence'] = ['looks good']
        with self.assertRaisesRegex(ValueError, 'path/sha256'):
            self.validate()

    def test_native_input_hash_must_match_its_archive(self):
        self.manifest['native_inputs']['linux-x64-gnu']['sha256'] = '0' * 64
        self.write_manifest()
        with self.assertRaisesRegex(ValueError, 'packaged bytes'):
            self.validate()

    def test_a_debian_package_must_hold_the_qualified_binary(self):
        deb(self.root / ('deb/cedegrid_' + V + '_amd64.deb'), {'./usr/bin/cedegrid': b'another binary'})
        for item in self.manifest['artifacts']:
            if item['path'] == 'deb/cedegrid_' + V + '_amd64.deb':
                path = self.root / item['path']
                item['sha256'], item['size'] = release.digest(path), path.stat().st_size
        self.write_manifest()
        with self.assertRaisesRegex(ValueError, 'Debian member|native input hash'):
            self.validate()

    def test_native_member_hashing_works_without_python_3_11_file_digest(self):
        python_3_10_hashlib = type('hashlib', (), {'sha256': staticmethod(hashlib.sha256)})
        with patch.object(release, 'hashlib', python_3_10_hashlib):
            self.assertTrue(self.validate()['stable_readiness'])

    def test_checksum_file_must_cover_exact_artifact_list(self):
        (self.root / 'SHA256SUMS').write_text('')
        with self.assertRaisesRegex(ValueError, 'SHA256SUMS'):
            self.validate()

    def test_artifact_symlink_is_rejected(self):
        path = self.root / ('pypi/cedegrid-' + V + '-py3-none-any.whl')
        other = self.base / 'moved-wheel'; path.rename(other); path.symlink_to(other)
        with self.assertRaisesRegex(ValueError, 'symlink'):
            self.validate()

    def test_freeze_writes_exact_sha256sums_before_qualification(self):
        (self.root / 'SHA256SUMS').unlink(); (self.root / 'source-snapshot.json').unlink()
        for gate in self.gates['required_gates']:
            gate.update(status='NOT_RUN', source_sha256=None, source_commit=None, evidence=[], artifact_sha256=[])
        self.gates['stable_readiness'] = False
        gates_path = self.root / 'gates.json'; gates_path.write_text(json.dumps(self.gates))
        with patch.object(sys, 'argv', ['release_manifest', '--packages', str(self.root), '--gates', str(gates_path), '--freeze']), contextlib.redirect_stdout(io.StringIO()):
            release.main()
        release.verify_checksums(self.root, self.manifest['artifacts'])


class AcceptedBlockedGateTests(CandidateFixture):
    """A hardware gate the maintainers cannot run may ship BLOCKED, only with a written acceptance."""

    def block(self, gate_id, accepted=True):
        gate = self.gate(gate_id)
        gate.update(status='BLOCKED', artifact_sha256=[], evidence=[],
                    reason='No Intel Mac on macOS 14 is available to the maintainers.')
        if accepted:
            gate['accepted'] = {'by': 'maintainer', 'on': '2026-12-02',
                                'reason': 'Released without this hardware; see docs/hardware-validation.md.'}
        return gate

    def blocked(self):
        self.gates['stable_readiness'] = False
        return self.assertRaisesRegex(ValueError, 'stable release blocked by')

    def test_an_accepted_blocked_hardware_gate_does_not_hold_the_release(self):
        self.block('PLATFORM-MACOS-X64')
        result = self.validate()
        self.assertTrue(result['stable_readiness'])
        self.assertEqual(result['accepted_blocked_gates'], ['PLATFORM-MACOS-X64'])
        self.assertEqual(result['unqualified_gates'], [])

    def test_a_blocked_gate_without_acceptance_holds_the_release(self):
        self.block('PLATFORM-MACOS-X64', accepted=False)
        with self.blocked():
            self.validate()

    def test_only_the_hardware_gates_may_be_accepted_blocked(self):
        self.assertEqual(release.HARDWARE_GATES, {
            'PLATFORM-LINUX-X64', 'PLATFORM-LINUX-ARM64', 'PLATFORM-MACOS-X64', 'PLATFORM-MACOS-ARM64',
            'RECOVERY-MACOS', 'PHYSICAL-THREE-HOST', 'GPU-RTX5060TI', 'GPU-L4', 'ARTIFACT-CONTROL'})
        for gate_id in sorted(release.REQUIRED - release.HARDWARE_GATES):
            with self.subTest(gate=gate_id):
                saved = copy.deepcopy(self.gates)
                self.block(gate_id)
                with self.blocked():
                    self.validate()
                self.gates = saved

    def test_an_incomplete_acceptance_does_not_count(self):
        changes = [('by', ''), ('on', 'today'), ('reason', ' '), ('extra', 'x')]
        for field, value in changes:
            with self.subTest(field=field):
                saved = copy.deepcopy(self.gates)
                self.block('GPU-L4')['accepted'][field] = value
                with self.blocked():
                    self.validate()
                self.gates = saved
        self.block('GPU-L4')['reason'] = ''
        with self.blocked():
            self.validate()

    def test_an_acceptance_holds_only_for_its_own_candidate(self):
        self.block('GPU-L4')['source_commit'] = 'b' * 40
        with self.blocked():
            self.validate()

    def test_evidence_kept_on_a_blocked_gate_is_still_checked(self):
        gate = self.block('PLATFORM-LINUX-X64')
        gate['evidence'] = [{'path': 'evidence/qualification.json', 'sha256': '0' * 64}]
        with self.assertRaisesRegex(ValueError, 'evidence hash mismatch'):
            self.validate()


class ReleaseFileTests(CandidateFixture):
    """0.3 ships files on GitHub Releases only (003 FR-073)."""

    def test_the_registry_gates_are_gone_and_the_file_gates_are_required(self):
        self.assertFalse({'PACKAGES-NPM', 'PACKAGES-PYPI'} & release.REQUIRED)
        self.assertLessEqual({'SDK-FILES', 'INSTALL-SCRIPT'}, release.REQUIRED)
        self.gate('INSTALL-SCRIPT')['id'] = 'PACKAGES-NPM'
        with self.assertRaisesRegex(ValueError, 'complete fixed'):
            self.validate()

    def test_no_native_npm_package_is_a_release_file(self):
        self.assertEqual([name for name in release.expected() if name.startswith('npm/')],
                         ['npm/cedegrid-' + V + '.tgz'])
        extra = self.root / ('npm/cedegrid-linux-x64-gnu-' + V + '.tgz')
        tar(extra, {'package/bin/cedegrid': b'native original linux-x64-gnu'})
        self.manifest['artifacts'].append({'path': extra.relative_to(self.root).as_posix(),
                                           'sha256': release.digest(extra), 'size': extra.stat().st_size})
        self.write_manifest()
        with self.assertRaisesRegex(ValueError, 'unexpected release artifact'):
            self.validate()

    def test_sha256sums_names_each_file_as_the_release_does(self):
        lines = (self.root / 'SHA256SUMS').read_text().splitlines()
        names = [line.split('  ', 1)[1] for line in lines]
        self.assertFalse([name for name in names if '/' in name])
        # The line install.sh looks for: two spaces, then the tarball's own name.
        tarball = 'cedegrid-' + V + '-linux-x64-gnu.tar.gz'
        self.assertEqual([line for line in lines if re.search('  ' + re.escape(tarball) + '$', line)],
                         [release.digest(self.root / release.standalone('linux-x64-gnu')) + '  ' + tarball])
        self.assertIn('install.sh', names)
        for name in ('cedegrid-' + V + '-py3-none-any.whl', 'cedegrid-' + V + '.tar.gz',
                     'cedegrid-' + V + '.tgz'):
            self.assertIn(name, names)

    def test_two_release_files_with_one_name_are_refused(self):
        twin = dict(self.manifest['artifacts'][0], path='evidence/' + Path(self.manifest['artifacts'][0]['path']).name)
        with self.assertRaisesRegex(ValueError, 'share a name'):
            release.checksums(self.manifest['artifacts'] + [twin])

    def test_the_install_script_gate_covers_the_script_and_both_linux_tarballs(self):
        gate = self.gate('INSTALL-SCRIPT')
        gate['artifact_sha256'] = [release.digest(self.root / release.INSTALL_SCRIPT)]
        self.gates['stable_readiness'] = False
        with self.assertRaisesRegex(ValueError, 'blocked by: INSTALL-SCRIPT$'):
            self.validate()

    def test_the_sdk_files_gate_covers_the_wheel_sdist_and_npm_tarball(self):
        gate = self.gate('SDK-FILES')
        gate['artifact_sha256'] = [release.digest(self.root / ('npm/cedegrid-' + V + '.tgz'))]
        self.gates['stable_readiness'] = False
        with self.assertRaisesRegex(ValueError, 'blocked by: SDK-FILES$'):
            self.validate()


class HomebrewFormulaTests(CandidateFixture):
    """003 T107: the formula installs this release's tarballs by their sha256."""

    def formula(self):
        return (self.root / release.HOMEBREW_FORMULA).read_text()

    def replace_formula(self, text):
        path = self.root / release.HOMEBREW_FORMULA
        path.write_text(text)
        for item in self.manifest['artifacts']:
            if item['path'] == release.HOMEBREW_FORMULA:
                item['sha256'], item['size'] = release.digest(path), path.stat().st_size
        self.write_manifest()
        (self.root / 'SHA256SUMS').write_text(release.checksums(self.manifest['artifacts']))
        self.gates['candidate']['artifacts'] = copy.deepcopy(self.manifest['artifacts'])

    def test_the_formula_names_each_tarball_with_its_sha256(self):
        text = self.formula()
        for target in build_packages.HOMEBREW_TARGETS:
            name = Path(release.standalone(target)).name
            self.assertIn('url "' + release_version.release_url(V) + '/' + name + '"\n      sha256 "'
                          + release.digest(self.root / release.standalone(target)) + '"', text)
        self.assertIn('version "' + V + '"', text)
        self.assertNotRegex(text, r'@[A-Z0-9_]+@')
        self.assertIn('cedegrid.rb', (self.root / 'SHA256SUMS').read_text())

    def test_a_formula_with_another_sha256_is_refused(self):
        linux = release.digest(self.root / release.standalone('linux-x64-gnu'))
        self.replace_formula(self.formula().replace(linux, '0' * 64))
        with self.assertRaisesRegex(ValueError, 'Homebrew formula does not install'):
            self.validate()

    def test_the_formula_needs_every_macos_and_linux_tarball(self):
        digests = {target: '0' * 64 for target in build_packages.HOMEBREW_TARGETS}
        del digests['darwin-x64']
        with self.assertRaisesRegex(RuntimeError, 'needs the darwin-x64 tarball'):
            build_packages.homebrew_formula(V, digests)

    def test_a_template_value_nothing_writes_is_refused(self):
        digests = {target: '0' * 64 for target in build_packages.HOMEBREW_TARGETS}
        template = self.base / 'template.rb'
        template.write_text((REPOSITORY / 'packaging/homebrew/cedegrid.rb').read_text() + '# @SHA256_WIN32_X64@\n')
        with patch.object(build_packages, 'HOMEBREW_TEMPLATE', template):
            with self.assertRaisesRegex(RuntimeError, 'values nothing writes'):
                build_packages.homebrew_formula(V, digests)

    def test_install_sh_downloads_from_the_same_release_address(self):
        script = (REPOSITORY / 'tools/install.sh').read_text()
        self.assertIn('base=${CEDEGRID_RELEASE_URL:-' + release_version.release_url('$version') + '}', script)


class HomebrewTapTests(unittest.TestCase):
    """The release job writes the published formula into the tap after checking it."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.base = Path(directory.name)
        self.release, self.tap = self.base / 'release', self.base / 'tap'
        self.release.mkdir(); self.tap.mkdir()
        self.digests = {target: hashlib.sha256(target.encode()).hexdigest()
                        for target in build_packages.HOMEBREW_TARGETS}
        self.publish(build_packages.homebrew_formula('1.4.2', self.digests))

    def publish(self, formula, listed=None):
        (self.release / 'cedegrid.rb').write_text(formula)
        sums = {'cedegrid-1.4.2-' + target + '.tar.gz': digest for target, digest in self.digests.items()}
        sums['cedegrid.rb'] = listed or hashlib.sha256(formula.encode()).hexdigest()
        (self.release / 'SHA256SUMS').write_text(''.join(d + '  ' + n + '\n' for n, d in sorted(sums.items())))

    def test_the_checked_formula_and_readme_are_written_once(self):
        formula = tap.checked_formula(self.release, '1.4.2')
        self.assertEqual(sorted(tap.write_tap(self.tap, formula)), ['Formula/cedegrid.rb', 'README.md'])
        self.assertEqual((self.tap / 'Formula/cedegrid.rb').read_text(), (self.release / 'cedegrid.rb').read_text())
        self.assertIn('brew install sidcatkr/cedegrid/cedegrid', (self.tap / 'README.md').read_text())
        self.assertEqual(tap.write_tap(self.tap, formula), [])

    def test_a_formula_not_matching_its_sha256sums_line_is_refused(self):
        self.publish(build_packages.homebrew_formula('1.4.2', self.digests), listed='0' * 64)
        with self.assertRaisesRegex(ValueError, 'SHA256SUMS line'):
            tap.checked_formula(self.release, '1.4.2')

    def test_a_formula_for_another_version_is_refused(self):
        with self.assertRaisesRegex(ValueError, 'not for version 1.4.3'):
            tap.checked_formula(self.release, '1.4.3')

    def test_a_download_from_outside_the_release_is_refused(self):
        formula = build_packages.homebrew_formula('1.4.2', self.digests)
        self.publish(formula.replace(release_version.release_url('1.4.2'), 'https://example.com/v1.4.2', 1))
        with self.assertRaisesRegex(ValueError, 'outside the 1.4.2 release'):
            tap.checked_formula(self.release, '1.4.2')

    def test_a_download_sha256sums_does_not_list_is_refused(self):
        formula = build_packages.homebrew_formula('1.4.2', self.digests)
        self.publish(formula.replace('linux-x64-gnu.tar.gz', 'linux-x64-musl.tar.gz'))
        with self.assertRaisesRegex(ValueError, 'linux-x64-musl'):
            tap.checked_formula(self.release, '1.4.2')

    def test_the_tap_readme_names_nothing_private(self):
        text = tap.TAP_README.read_text()
        self.assertEqual(re.findall(r'https://[^\s)]+', text),
                         ['https://github.com/sidcatkr/CedeGrid/releases', 'https://github.com/sidcatkr/CedeGrid'])


class ReleaseNotesTests(unittest.TestCase):
    """release.yml publishes docs/release.md as the notes, where relative links do not resolve."""

    def test_every_link_is_absolute_and_repository_links_name_the_release_tag(self):
        text = (REPOSITORY / 'docs/release.md').read_text()
        cargo = (REPOSITORY / 'Cargo.toml').read_text()
        prefix = release_version.table_value(cargo, 'package', 'repository') + '/blob/v' + V + '/'
        inline = re.findall(r'\]\(([^)\s]+)\)', text)
        defined = re.findall(r'^\[[^\]]+\]:\s*(\S+)\s*$', text, re.M)
        self.assertTrue(defined)
        for target in inline + defined:
            with self.subTest(target=target):
                self.assertRegex(target, r'^https://')
                if target.startswith(prefix):
                    self.assertTrue((REPOSITORY / target[len(prefix):].partition('#')[0]).is_file())
                else:
                    self.assertNotIn('/CedeGrid/blob/', target)
        for key in re.findall(r'\]\[([^\]]+)\]', text):
            self.assertIn('\n[' + key + ']: ', text)


class ReleaseVersionTests(unittest.TestCase):
    def root(self, cargo, python, npm):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        (root / 'python').mkdir(); (root / 'npm').mkdir()
        (root / 'Cargo.toml').write_text('[package]\nname = "cedegrid"\nversion = "' + cargo + '"\n\n'
                                         '[dependencies]\nversion = "9.9.9"\n')
        (root / 'python/pyproject.toml').write_text('[project]\nname = "cedegrid"\nversion = "' + python + '"\n')
        (root / 'npm/package.json').write_text(json.dumps({'name': 'cedegrid', 'version': npm}))
        return root

    def test_the_version_is_cargo_tomls_package_version(self):
        self.assertEqual(release_version.check(self.root('1.4.2', '1.4.2', '1.4.2')), '1.4.2')
        self.assertEqual(release_version.gates_path('1.4.2', REPOSITORY).name, 'release-1.4-gates.json')
        self.assertEqual(release.VERSION, release_version.version())

    def test_an_sdk_manifest_on_another_version_stops_the_build(self):
        with self.assertRaisesRegex(ValueError, 'npm/package.json has 1.4.1'):
            release_version.check(self.root('1.4.2', '1.4.2', '1.4.1'))
        with self.assertRaisesRegex(ValueError, 'python/pyproject.toml has 1.3.0'):
            release_version.check(self.root('1.4.2', '1.3.0', '1.4.2'))

    def test_the_0_3_gates_file_lists_exactly_the_required_gates(self):
        gates = json.loads((REPOSITORY / 'docs/release-0.3-gates.json').read_text())
        self.assertEqual(gates['target_release'], '0.3.0')
        self.assertEqual({row['id'] for row in gates['required_gates']}, release.REQUIRED)
        self.assertEqual(len(gates['required_gates']), len(release.REQUIRED))
        self.assertIs(gates['stable_readiness'], False)

    def test_a_malformed_version_is_refused(self):
        with self.assertRaisesRegex(ValueError, 'MAJOR.MINOR.PATCH'):
            release_version.version(self.root('1.4', '1.4', '1.4'))


class WorkflowTests(unittest.TestCase):
    def test_release_and_candidate_actions_are_immutable(self):
        for name in ('release.yml', 'release-candidate.yml'):
            source = (REPOSITORY / '.github/workflows' / name).read_text()
            uses = re.findall(r'uses:\s+([^\s#]+)', source)
            self.assertTrue(uses)
            self.assertTrue(all(re.search(r'@[0-9a-f]{40}$', item) for item in uses), uses)

    def test_the_candidate_builds_both_debian_architectures_once(self):
        # 005 FR-033: the packages come from the candidate's own Linux binaries, never rebuilt.
        source = (REPOSITORY / '.github/workflows/release-candidate.yml').read_text()
        self.assertEqual(source.count('tools/build_deb.py'), 1)
        for pair in ('linux-x64-gnu:amd64', 'linux-arm64-gnu:arm64'):
            self.assertIn(pair, source)
        # The packages carry the license and notices of the CLI archive of the same binary.
        self.assertIn('--standalone "candidate/standalone/cedegrid-$RELEASE_VERSION-${pair%%:*}.tar.gz"', source)

    def test_acceptance_runs_on_a_hosted_runner_and_takes_only_checked_records(self):
        # No self-hosted runner: nothing in a public log names a machine, a path or an account.
        source = (REPOSITORY / '.github/workflows/release-candidate.yml').read_text()
        job = source[source.index('  accept-qualified:'):]
        self.assertIn('runs-on: ubuntu-22.04', job)
        for forbidden in ('self-hosted', 'QUALIFIED_CANDIDATE_DIRECTORY', 'vars.'):
            self.assertNotIn(forbidden, job)
        self.assertIn("'cedegrid-unqualified-'+os.environ['RELEASE_VERSION']", job)
        self.assertIn("data['head_sha']==os.environ['GITHUB_SHA']", job)
        self.assertIn("assert view['isDraft']", job)
        self.assertIn('PRIVACY_WORDS: ${{ secrets.PRIVACY_WORDS }}', job)
        self.assertIn('qualification_evidence.py unpack records/qualification-evidence.tar candidate --sha256', job)
        self.assertLess(job.index('qualification_evidence.py unpack'), job.index('--require-stable'))
        self.assertLess(job.index('--require-stable'), job.index('actions/upload-artifact'))

    def test_no_workflow_writes_a_step_summary(self):
        for path in sorted((REPOSITORY / '.github/workflows').glob('*.yml')):
            self.assertNotIn('GITHUB_STEP_SUMMARY', path.read_text(), path.name)

    def test_publish_workflow_does_not_rebuild_or_repack(self):
        source = (REPOSITORY / '.github/workflows/release.yml').read_text()
        for forbidden in ('npm run build', 'npm pack', 'uv build', 'build_packages.py', 'build_native.py',
                          'build_deb.py'):
            self.assertNotRegex(source, r'\b' + re.escape(forbidden) + r'\b')
        self.assertIn('artifact-ids:', source)
        self.assertIn('id-token: write', source)

    def test_no_workflow_publishes_to_npm_or_pypi(self):
        # 003 FR-073: the release is GitHub Release files only.
        for path in sorted((REPOSITORY / '.github/workflows').glob('*.yml')):
            source = path.read_text()
            for forbidden in ('npm publish', 'publish_packages', 'gh-action-pypi-publish', 'registry-url',
                              'twine', 'NPM_TOKEN', 'NODE_AUTH_TOKEN'):
                with self.subTest(workflow=path.name, forbidden=forbidden):
                    self.assertFalse(forbidden in source, forbidden + ' in ' + path.name)

    def test_crates_io_publishes_only_when_asked(self):
        # 003 T107: the second channel runs only on the owner's release go, after the release.
        source = (REPOSITORY / '.github/workflows/release.yml').read_text()
        self.assertRegex(source, r'publish_crate:\n(?:\s+\w+: .*\n)*?\s+default: false\n')
        # Two jobs of their own after the release. The check builds the package, which runs
        # dependency build scripts, on a runner with no secret and no release environment; the
        # upload runs on a fresh runner and builds nothing, so the registry token never shares
        # a runner with a build script or with the release's write and signing permissions.
        check = source[source.index('\n  crate-check:\n'):source.index('\n  crate:\n')]
        upload = source[source.index('\n  crate:\n'):source.index('\n  # The tap behind')]
        for job in (check, upload):
            self.assertIn('    if: inputs.publish && inputs.publish_crate\n', job)
            self.assertIn('    permissions:\n      contents: read\n', job)
            for forbidden in ('contents: write', 'id-token', 'attestations', 'GH_TOKEN'):
                self.assertNotIn(forbidden, job)
        self.assertIn('    needs: release\n', check)
        self.assertIn(' package --locked', check)
        self.assertNotIn('environment:', check)
        self.assertNotIn('secrets.', check)
        self.assertIn('    needs: [release, crate-check]\n', upload)
        self.assertIn('secrets.CARGO_REGISTRY_TOKEN', upload)
        self.assertIn('publish --locked --no-verify', upload)
        self.assertNotIn(' package --locked', upload)
        self.assertNotIn('cargo build', upload)
        self.assertEqual(source.count('secrets.CARGO_REGISTRY_TOKEN'), 1)
        release = source[source.index('\n  release:\n'):source.index('\n  crate-check:\n')]
        self.assertNotIn('CARGO_REGISTRY_TOKEN', release)

    def test_the_tap_is_updated_after_the_release_and_only_when_publishing(self):
        source = (REPOSITORY / '.github/workflows/release.yml').read_text()
        job = source[source.index('\n  homebrew-tap:\n'):]
        self.assertIn('    needs: release\n', job)
        self.assertIn('    if: inputs.publish\n', job)
        self.assertIn('secrets.HOMEBREW_TAP_TOKEN', job)
        self.assertIn('tools/update_homebrew_tap.py', job)
        self.assertIn('::add-mask::', job)
        self.assertNotIn('HOMEBREW_TAP_TOKEN', source[:source.index('\n  homebrew-tap:\n')])

    def test_release_workflows_take_the_version_from_cargo_toml(self):
        for name in ('release.yml', 'release-candidate.yml'):
            source = (REPOSITORY / '.github/workflows' / name).read_text()
            self.assertTrue('tools/release_version.py' in source, name)
            literal = re.findall(r'\b\d+\.\d+\.\d+-(?:source|gnu)|\bv\d+\.\d+\.\d+\b|qualified-\d|--version \d', source)
            self.assertEqual(literal, [], name)


if __name__ == '__main__':
    unittest.main()
