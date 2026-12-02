"""tools/qualification_evidence.py: the records a release takes from the qualifying machines.

Private-looking values are built from pieces so this file itself passes the source export's
privacy scan.
"""
import contextlib
import hashlib
import io
import json
import os
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'tools'))
import qualification_evidence as records  # noqa: E402

WORDS = ['private-host-name']
CLEAN = '\n'.join([
    'Installed cedegrid 0.3.0 into /home/user/.local/bin/cedegrid.',
    '-rwxr-xr-x 1 user user 22375112 Dec  2 16:09 cedegrid',
    '  [ok] user: ID 1000, not root',
    'cedegrid-broker: uid=1234 pid=42 kind=status',
    'Host 20 000 m CPU, GPU-<uuid> 8192 MiB',
    'served on 127.0.0.1 and 192.0.2.10, ::1, 2001:db8::7',
    '> cedegrid@0.3.0 test',
    'a reply from noreply@cedegrid.invalid at 16:09:44',
]) + '\n'
PRIVATE = {
    'home path': '/ho' + 'me/alice/run.log',
    'IPv4 address': 'reached ' + '10.' + '20.30.40',
    'IPv6 address': 'reached fd12:3456:789a::' + '1',
    'MAC address': 'link 3c:22:fb:' + '01:02:03',
    'email address': 'from alice' + '@mail.private-domain.org',
    'account at a host': 'alice' + '@buildbox $ ls',
    'local host name': 'ping buildbox' + '.local',
    'private network name': 'node.tail1234.' + 'ts' + '.net',
    'user ID': 'uid=' + '1002 gid=1002',
    'file owner': '-rw-r--r-- 1 alice' + ' staff 5 Dec  2 a.log',
    'macOS temporary path': '/var/' + 'folders/rb/xyz/T/tmp1',
    'dashed home path': '-Users' + '-alice-Development-',
    'GPU UUID': 'GPU-d0b1b341' + '-e35b-55ce-5b6e-efa120136f69',
    'private word': 'deployed on Private-Host-Name today',
}


def candidate(directory: Path, files: dict) -> Path:
    (directory / 'evidence').mkdir(parents=True)
    gates = {'required_gates': [{'id': 'SDK-FILES', 'evidence': [{'path': name, 'sha256': '0' * 64}
                                                                 for name in sorted(files)]}]}
    (directory / 'gates.json').write_text(json.dumps(gates))
    for name, text in files.items():
        (directory / name).write_text(text)
    return directory


class QualificationEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)

    def tearDown(self):
        self.temp.cleanup()

    def failure(self, files):
        error = io.StringIO()
        with contextlib.redirect_stderr(error), self.assertRaises(SystemExit):
            records.check(files, WORDS)
        return error.getvalue()

    def test_clean_records_pass_and_pack_the_same_way_every_time(self):
        files = records.records(candidate(self.root / 'a', {'evidence/run.log': CLEAN}))
        records.check(files, WORDS)
        first, second = records.pack(files), records.pack(dict(reversed(list(files.items()))))
        self.assertEqual(first, second)
        tar = self.root / 'records.tar'
        tar.write_bytes(first)
        self.assertEqual(records.unpack(tar), files)

    def test_each_kind_of_private_value_fails_without_being_printed(self):
        for kind, text in PRIVATE.items():
            with self.subTest(kind=kind):
                printed = self.failure({'gates.json': json.dumps({'required_gates': [
                    {'evidence': [{'path': 'evidence/run.log'}]}]}).encode(),
                    'evidence/run.log': (CLEAN + text + '\n').encode()})
                self.assertIn('evidence/run.log', printed)
                for piece in ('alice', '10.' + '20.30.40', 'fd12', '3c:22', 'buildbox', 'tail1234', '1002',
                              'd0b1b341', 'Private-Host', 'rb/xyz'):
                    self.assertNotIn(piece, printed)

    def test_gates_json_is_checked_too(self):
        printed = self.failure({'gates.json': json.dumps({'required_gates': [], 'by': PRIVATE['private word']}).encode()})
        self.assertIn('gates.json', printed)

    def test_the_evidence_must_be_exactly_what_gates_json_names(self):
        directory = candidate(self.root / 'b', {'evidence/run.log': CLEAN})
        (directory / 'evidence' / 'extra.log').write_text(CLEAN)
        with self.assertRaisesRegex(SystemExit, 'exactly the ones'):
            records.check(records.records(directory), WORDS)

    def test_unpack_takes_nothing_but_the_records(self):
        def tar(members):
            stream = io.BytesIO()
            with tarfile.open(fileobj=stream, mode='w') as archive:
                for info, data in members:
                    archive.addfile(info, io.BytesIO(data) if data is not None else None)
            path = self.root / f'bad-{len(list(self.root.iterdir()))}.tar'
            path.write_bytes(stream.getvalue())
            return path

        def member(name, data=b'x', kind=tarfile.REGTYPE):
            info = tarfile.TarInfo(name)
            info.type, info.size = kind, len(data) if kind == tarfile.REGTYPE else 0
            if kind == tarfile.SYMTYPE:
                info.linkname = '/etc/passwd'
            return info, data if kind == tarfile.REGTYPE else None

        gates = member('gates.json', b'{}')
        for members in ([gates, member('../escape')], [gates, member('evidence/../../x')],
                        [gates, member('other.txt')], [gates, member('evidence/sub/a.log')],
                        [gates, member('evidence/link', kind=tarfile.SYMTYPE)],
                        [gates, member('evidence/a.log'), member('evidence/a.log')],
                        [member('evidence/a.log')],
                        [gates, member('evidence/big.log', b'x' * (records.MAX_FILE_BYTES + 1))]):
            with self.subTest(names=[info.name for info, _ in members]):
                with self.assertRaises(SystemExit):
                    records.unpack(tar(members))

    def test_unpack_command_needs_the_sha256_and_private_words(self):
        files = records.records(candidate(self.root / 'c', {'evidence/run.log': CLEAN}))
        tar = self.root / 'records.tar'
        tar.write_bytes(records.pack(files))
        destination = self.root / 'build'
        destination.mkdir()
        (destination / 'gates.json').write_text('{"from": "the build"}')
        digest = hashlib.sha256(tar.read_bytes()).hexdigest()

        def run(*argv, words='private-host-name'):
            with patch.dict(os.environ, {'PRIVACY_WORDS': words}), \
                    patch.object(sys, 'argv', ['qualification_evidence', *argv]), \
                    contextlib.redirect_stdout(io.StringIO()):
                records.main()

        with self.assertRaisesRegex(SystemExit, 'does not match'):
            run('unpack', str(tar), str(destination), '--sha256', '0' * 64)
        with self.assertRaisesRegex(SystemExit, 'no private words'):
            run('unpack', str(tar), str(destination), '--sha256', digest, words='')
        run('unpack', str(tar), str(destination), '--sha256', digest)
        self.assertEqual((destination / 'evidence' / 'run.log').read_text(), CLEAN)
        self.assertNotIn('the build', (destination / 'gates.json').read_text())

    def test_pack_refuses_private_records_and_writes_nothing(self):
        directory = candidate(self.root / 'd', {'evidence/run.log': CLEAN + PRIVATE['home path'] + '\n'})
        out = self.root / 'out.tar'
        with patch.dict(os.environ, {'PRIVACY_WORDS': 'private-host-name'}), \
                patch.object(sys, 'argv', ['qualification_evidence', 'pack', str(directory), '--out', str(out)]), \
                contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            records.main()
        self.assertFalse(out.exists())


if __name__ == '__main__':
    unittest.main()
