"""tools/install.sh against release files served on loopback (003 FR-073, SC-012).

Each case runs the script with an empty HOME and a PATH of chosen tools: it installs the pinned
version into ~/.local/bin, updates an earlier install when run again, and stops with nothing
installed on a changed tarball, a missing checksum line, no checksum tool, or root.
"""
import hashlib
import http.server
import io
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / 'tools' / 'install.sh'
sys.path.insert(0, str(ROOT / 'tools'))
import build_packages  # noqa: E402
import release_version  # noqa: E402
VERSION = '9.8.7'
TARGET = 'linux-x64-gnu'
TARBALL = f'cedegrid-{VERSION}-{TARGET}.tar.gz'
TOOLS = ['sh', 'curl', 'tar', 'gzip', 'mktemp', 'mkdir', 'cp', 'mv', 'chmod', 'rm', 'grep', 'cut',
         'uname', 'id', 'cat', 'env']


def tarball(content: bytes, version: str = VERSION) -> bytes:
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode='w:gz') as archive:
        info = tarfile.TarInfo(f'cedegrid-{version}-{TARGET}/cedegrid')
        info.size = len(content)
        info.mode = 0o755
        archive.addfile(info, io.BytesIO(content))
    return stream.getvalue()


class Release:
    """The release directory on a loopback HTTP server."""

    def __init__(self, files: dict):
        self.directory = tempfile.TemporaryDirectory(dir=Path.home())
        for name, data in files.items():
            (Path(self.directory.name) / name).write_bytes(data)
        handler = lambda *args: http.server.SimpleHTTPRequestHandler(  # noqa: E731
            *args, directory=self.directory.name)
        http.server.SimpleHTTPRequestHandler.log_message = lambda *args: None
        self.server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f'http://127.0.0.1:{self.server.server_address[1]}'

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.directory.cleanup()


class InstallScriptTest(unittest.TestCase):
    def setUp(self):
        self.content = b'#!/bin/sh\necho cedegrid 9.8.7\n'
        self.archive = tarball(self.content)
        self.sums = f'{hashlib.sha256(self.archive).hexdigest()}  {TARBALL}\n'.encode()
        self.home = tempfile.TemporaryDirectory(dir=Path.home())
        self.tools = tempfile.TemporaryDirectory(dir=Path.home())

    def tearDown(self):
        self.home.cleanup()
        self.tools.cleanup()

    def path(self, extra=(), leave_out=()):
        """A PATH with only the tools the script may use."""
        directory = Path(self.tools.name) / f'bin-{len(list(Path(self.tools.name).iterdir()))}'
        directory.mkdir()
        for tool in [*TOOLS, 'sha256sum', 'shasum', *extra]:
            found = shutil.which(tool)
            if found and tool not in leave_out and not (directory / tool).exists():
                (directory / tool).symlink_to(found)
        return directory

    def run_script(self, files, bin_dir, env=None, script=SCRIPT):
        """Runs the script against these release files; an env value of None unsets it."""
        release = Release(files)
        try:
            environment = {
                'HOME': self.home.name,
                'PATH': str(bin_dir),
                'CEDEGRID_VERSION': VERSION,
                'CEDEGRID_TARGET': TARGET,
                'CEDEGRID_RELEASE_URL': release.url,
                **(env or {}),
            }
            environment = {name: value for name, value in environment.items() if value is not None}
            return subprocess.run(['sh', str(script)], env=environment, capture_output=True,
                                  text=True, timeout=60, executable=shutil.which('sh'))
        finally:
            release.close()

    def installed(self):
        return Path(self.home.name) / '.local' / 'bin' / 'cedegrid'

    def test_installs_the_pinned_version_into_the_users_bin(self):
        result = self.run_script({TARBALL: self.archive, 'SHA256SUMS': self.sums}, self.path())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.installed().read_bytes(), self.content)
        self.assertTrue(os.access(self.installed(), os.X_OK))
        self.assertIn(f'Installed cedegrid {VERSION}', result.stdout)
        # ~/.local/bin is not on this PATH, and the script says so.
        self.assertIn('is not on PATH', result.stdout)

    def release_files(self, version, content):
        archive = tarball(content, version)
        name = f'cedegrid-{version}-{TARGET}.tar.gz'
        return {name: archive, 'SHA256SUMS': f'{hashlib.sha256(archive).hexdigest()}  {name}\n'.encode()}

    def release_copy(self, version):
        """install.sh as a release attaches it, with that release's version written in."""
        script = Path(self.tools.name) / f'install-{version}.sh'
        script.write_text(build_packages.install_script(version))
        return script

    def test_a_releases_own_copy_installs_its_version_with_nothing_set(self):
        # releases/latest/download/install.sh is the newest release's copy, so it installs the
        # newest version.
        result = self.run_script(self.release_files('9.8.8', b'newer'), self.path(),
                                 env={'CEDEGRID_VERSION': None}, script=self.release_copy('9.8.8'))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.installed().read_bytes(), b'newer')
        self.assertIn('Installed cedegrid 9.8.8', result.stdout)

    def test_an_explicit_version_installs_that_release(self):
        result = self.run_script(self.release_files(VERSION, b'pinned'), self.path(),
                                 env={'CEDEGRID_VERSION': VERSION}, script=self.release_copy('9.8.8'))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.installed().read_bytes(), b'pinned')
        self.assertIn(f'Installed cedegrid {VERSION}', result.stdout)

    def test_running_it_again_updates_the_install(self):
        first = self.run_script(self.release_files(VERSION, b'older'), self.path(),
                                env={'CEDEGRID_VERSION': None}, script=self.release_copy(VERSION))
        self.assertEqual(first.returncode, 0, first.stderr)
        second = self.run_script(self.release_files('9.8.8', b'newer'), self.path(),
                                 env={'CEDEGRID_VERSION': None}, script=self.release_copy('9.8.8'))
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(self.installed().read_bytes(), b'newer')
        self.assertIn('to cedegrid 9.8.8', second.stdout)
        self.assertIn('local agent', second.stdout)
        self.assertEqual(sorted(path.name for path in self.installed().parent.iterdir()), ['cedegrid'])

    def test_a_failed_update_keeps_the_earlier_install(self):
        self.installed().parent.mkdir(parents=True)
        self.installed().write_bytes(b'earlier')
        files = self.release_files('9.8.8', b'newer')
        files['SHA256SUMS'] = files['SHA256SUMS'].replace(files['SHA256SUMS'][:8], b'00000000')
        result = self.run_script(files, self.path(), env={'CEDEGRID_VERSION': None},
                                 script=self.release_copy('9.8.8'))
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.installed().read_bytes(), b'earlier')

    def test_the_readme_leads_with_the_latest_release_copy(self):
        repository = release_version.RELEASE_URL.split('/releases/')[0]
        latest = repository + '/releases/latest/download/install.sh'
        install = (ROOT / 'README.md').read_text().split('\n## Install\n', 1)[1]
        self.assertLess(install.index(latest), install.index(repository + '/releases/download/v<version>/install.sh'))
        self.assertIn(latest, SCRIPT.read_text())

    def test_a_changed_byte_installs_nothing(self):
        changed = bytearray(self.archive)
        changed[len(changed) // 2] ^= 0xFF
        result = self.run_script({TARBALL: bytes(changed), 'SHA256SUMS': self.sums}, self.path())
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('does not match', result.stderr)
        self.assertFalse(self.installed().exists())

    def test_a_tarball_without_a_checksum_line_installs_nothing(self):
        result = self.run_script({TARBALL: self.archive, 'SHA256SUMS': b'0  other.tar.gz\n'},
                                 self.path())
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('no line for', result.stderr)
        self.assertFalse(self.installed().exists())

    def test_two_checksum_lines_for_the_tarball_install_nothing(self):
        # The name is matched as text, once: a second line, or a name that only matches as a
        # pattern, gives no checksum to trust.
        other = hashlib.sha256(b'other').hexdigest()
        doubled = self.sums + f'{other}  {TARBALL}\n'.encode()
        result = self.run_script({TARBALL: self.archive, 'SHA256SUMS': doubled}, self.path())
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('no line for', result.stderr)
        self.assertFalse(self.installed().exists())
        lookalike = self.sums.replace(b'.tar.gz', b'xtarxgz')
        result = self.run_script({TARBALL: self.archive, 'SHA256SUMS': lookalike}, self.path())
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('no line for', result.stderr)
        self.assertFalse(self.installed().exists())

    def test_without_a_checksum_tool_it_installs_nothing(self):
        result = self.run_script({TARBALL: self.archive, 'SHA256SUMS': self.sums},
                                 self.path(leave_out=('sha256sum', 'shasum')))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('sha256sum nor shasum', result.stderr)
        self.assertFalse(self.installed().exists())

    def test_as_root_it_refuses(self):
        bin_dir = self.path(leave_out=('id',))
        (bin_dir / 'id').write_text('#!/bin/sh\necho 0\n')
        (bin_dir / 'id').chmod(0o755)
        result = self.run_script({TARBALL: self.archive, 'SHA256SUMS': self.sums}, bin_dir)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('without sudo', result.stderr)
        self.assertFalse(self.installed().exists())

    def test_a_plain_http_url_off_loopback_is_refused(self):
        result = subprocess.run(
            ['sh', str(SCRIPT)],
            env={'HOME': self.home.name, 'PATH': str(self.path()), 'CEDEGRID_VERSION': VERSION,
                 'CEDEGRID_TARGET': TARGET, 'CEDEGRID_RELEASE_URL': 'http://192.0.2.1/release'},
            capture_output=True, text=True, timeout=60)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('must use https', result.stderr)
        self.assertFalse(self.installed().exists())


if __name__ == '__main__':
    unittest.main()
