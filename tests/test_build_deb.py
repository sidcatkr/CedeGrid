import importlib.util
import io
import os
import tarfile
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('build_deb', ROOT / 'tools' / 'build_deb.py')
build_deb = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(build_deb)


def tree(root):
    return sorted(
        (str(path.relative_to(root)), path.stat().st_mode & 0o777)
        for path in root.rglob('*')
        if path.is_file()
    )


NOTICES = {
    'LICENSE': (ROOT / 'LICENSE').read_bytes(),
    'NOTICE': (ROOT / 'NOTICE').read_bytes(),
    'THIRD_PARTY_NOTICES.md': b'# Native dependency notices\n',
}


def standalone(work, binary, members=None):
    """A CLI archive laid out as the release's, holding the binary and the notices."""
    archive = work / 'cedegrid-0.3.0-linux-x64-gnu.tar.gz'
    files = {'cedegrid': binary.read_bytes(), **NOTICES} if members is None else members
    with tarfile.open(archive, 'w:gz') as stream:
        for name, data in files.items():
            info = tarfile.TarInfo('cedegrid-0.3.0-linux-x64-gnu/' + name)
            info.size = len(data)
            stream.addfile(info, io.BytesIO(data))
    return archive


class BuildDebTest(unittest.TestCase):
    def test_cli_package_holds_the_binary_and_its_notices(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            binary = work / 'cedegrid'
            binary.write_bytes(b'\x7fELF GLIBC_2.17\0GLIBC_2.39\0GLIBC_2.4\0')
            old = os.umask(0o002)
            try:
                build_deb.stage_cli(work / 'cli', binary, '0.3.0', 'amd64', NOTICES)
            finally:
                os.umask(old)
            self.assertEqual(
                tree(work / 'cli'),
                [
                    ('DEBIAN/control', 0o644),
                    ('usr/bin/cedegrid', 0o755),
                    ('usr/share/doc/cedegrid/NOTICE', 0o644),
                    ('usr/share/doc/cedegrid/THIRD_PARTY_NOTICES.md', 0o644),
                    ('usr/share/doc/cedegrid/copyright', 0o644),
                ],
            )
            control = (work / 'cli' / 'DEBIAN' / 'control').read_text()
            self.assertIn('Package: cedegrid\n', control)
            self.assertIn('Version: 0.3.0\n', control)
            self.assertIn('Architecture: amd64\n', control)
            self.assertIn('Depends: libc6 (>= 2.39)\n', control)
            doc = work / 'cli' / 'usr' / 'share' / 'doc' / 'cedegrid'
            self.assertEqual((doc / 'NOTICE').read_bytes(), NOTICES['NOTICE'])
            self.assertEqual((doc / 'THIRD_PARTY_NOTICES.md').read_bytes(), NOTICES['THIRD_PARTY_NOTICES.md'])
            self.assert_copyright(doc / 'copyright')
            for path in (work / 'cli').rglob('*'):
                if path.is_dir():
                    self.assertEqual(path.stat().st_mode & 0o777, 0o755, path)

    def test_system_package_holds_the_contract_files_scripts_and_notices(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            build_deb.stage_system(work / 'system', ROOT / 'packaging' / 'deb', '0.3.0', 'arm64', NOTICES)
            self.assertEqual(
                tree(work / 'system'),
                [
                    ('DEBIAN/control', 0o644),
                    ('DEBIAN/postinst', 0o755),
                    ('DEBIAN/postrm', 0o755),
                    ('DEBIAN/prerm', 0o755),
                    ('usr/lib/systemd/system/cedegrid-broker.service', 0o644),
                    ('usr/lib/systemd/system/cedegrid-broker.socket', 0o644),
                    ('usr/lib/systemd/system/cedegrid.slice', 0o644),
                    ('usr/lib/systemd/system/cedegrid_idle.slice', 0o644),
                    ('usr/lib/sysusers.d/cedegrid-system.conf', 0o644),
                    ('usr/share/doc/cedegrid-system/NOTICE', 0o644),
                    ('usr/share/doc/cedegrid-system/copyright', 0o644),
                ],
            )
            control = (work / 'system' / 'DEBIAN' / 'control').read_text()
            self.assertIn('Depends: cedegrid (= 0.3.0), systemd (>= 249)\n', control)
            self.assert_copyright(work / 'system' / 'usr' / 'share' / 'doc' / 'cedegrid-system' / 'copyright')

    def assert_copyright(self, path):
        text = path.read_text()
        self.assertTrue(text.startswith('Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/\n'))
        self.assertIn('\nLicense: Apache-2.0\n', text)
        holder = next(line for line in NOTICES['NOTICE'].decode().splitlines() if line.startswith('Copyright '))
        self.assertIn('\nCopyright: ' + holder.removeprefix('Copyright ').rstrip('.') + '\n', text)
        # The full license text follows, one space in, with " ." for each blank line.
        body = [line[1:] if line != ' .' else '' for line in text.split('\nLicense: Apache-2.0\n', 2)[2].splitlines()]
        self.assertEqual('\n'.join(body).strip(), NOTICES['LICENSE'].decode().strip())

    def test_notices_come_from_the_cli_archive_with_the_same_binary(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            binary = work / 'cedegrid'
            binary.write_bytes(b'\x7fELF binary')
            self.assertEqual(build_deb.release_notices(standalone(work, binary), binary), NOTICES)
            other = work / 'other'
            other.write_bytes(b'\x7fELF other')
            with self.assertRaisesRegex(ValueError, 'binary'):
                build_deb.release_notices(standalone(work, binary), other)
            with self.assertRaisesRegex(ValueError, 'THIRD_PARTY_NOTICES.md'):
                build_deb.release_notices(
                    standalone(work, binary, {'cedegrid': binary.read_bytes(), 'LICENSE': b'x', 'NOTICE': b'y'}),
                    binary)


if __name__ == '__main__':
    unittest.main()


class GlibcFloorTest(unittest.TestCase):
    def test_floor_is_the_newest_named_version_and_never_below_2_35(self):
        with tempfile.TemporaryDirectory() as work:
            binary = Path(work) / 'b'
            binary.write_bytes(b'GLIBC_2.2.5\0GLIBC_2.17\0')
            self.assertEqual(build_deb.glibc_floor(binary), '2.35')
            binary.write_bytes(b'GLIBC_2.38\0GLIBC_2.39\0')
            self.assertEqual(build_deb.glibc_floor(binary), '2.39')
