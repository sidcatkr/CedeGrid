#!/usr/bin/env python3
"""Pack, unpack and privacy-check a candidate's qualification records.

The records are gates.json and evidence/*: the only files a release takes from the machines
that qualified it. Everything else comes from the candidate build run. `pack` writes them as one
reproducible tar after the privacy check passes and prints its sha256; `unpack` takes them out of
that tar into a candidate directory and refuses anything else; `check` runs the privacy check
alone. The check never prints what it found, only the file, the line and the kind, so a failure
in a public log does not repeat the private value.

Private words (host names, account names, a private network's name) cannot be listed in a public
repository. They come from a file (--private-words) or from the PRIVACY_WORDS environment
variable, one per line, and match case-insensitively anywhere in the records.
"""
from __future__ import annotations

import argparse
import hashlib
import io
import ipaddress
import json
import os
import re
import sys
import tarfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pack_source_review import inspect_text  # noqa: E402

TAR_NAME = 'qualification-evidence.tar'
MAX_FILE_BYTES = 8 * 1024 * 1024
MAX_TOTAL_BYTES = 64 * 1024 * 1024
MAX_FILES = 256
EVIDENCE_NAME = re.compile(r'evidence/[A-Za-z0-9][A-Za-z0-9._-]{0,127}\Z')

# Placeholders that may appear where an account, a group or a user ID would.
PLACEHOLDER_ACCOUNTS = {'root', 'user', 'users', 'test', 'cedegrid', 'runner', 'docker', 'staff',
                        'wheel', 'admin', 'nogroup', 'nobody', 'clean', 'changed', 'sdk'}
# 0, the first accounts on macOS and Linux, a hosted runner's, nobody, and the synthetic IDs the
# test suite prints.
PLACEHOLDER_UIDS = {0, 501, 1000, 1001, 65534, *range(1234, 1241), *range(2002, 2008), 4141}
EXAMPLE_DOMAINS = ('example.com', 'example.org', 'example.net', '.invalid', '.example')

CHECKS = (
    ('a private path',
     re.compile(r'/(?:private/)?var/folders/|/Volumes/|/media/[^/\s]+/|[A-Za-z]:\\Users\\')),
    ('a home path written with dashes', re.compile(r'-(?:Users|home)-(?!user-|runner-|test-)[A-Za-z0-9_.]+-')),
    ('a local or private network host name',
     re.compile(r'\b[\w-]+\.(?:local|lan|internal|home\.arpa|ts\.net)\b|\btail(?:net|scale)\b', re.I)),
    ('a GPU UUID', re.compile(r'GPU-[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-')),
    ('a MAC address', re.compile(r'\b(?:[0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}\b')),
)
EMAIL = re.compile(r'\b[\w.+-]+@((?:[\w-]+\.)+[A-Za-z]{2,})\b')
LOGIN = re.compile(r'(?<![\w./@-])([a-z_][\w-]*)@([a-z][\w-]*)(?![\w.@-])')
UID = re.compile(r'\b(?:uid=|UID[:= ]\s*|user: ID |user-|/run/user/)(\d+)')
LS_OWNER = re.compile(r'^[-dlcbps][-rwxsStT]{9}[@+.]?\s+\d+\s+(\S+)\s+(\S+)\s', re.M)
IPV6 = re.compile(r'(?<![\w:.])[0-9A-Fa-f]{0,4}(?::[0-9A-Fa-f]{0,4}){2,7}(?![\w:])')


def private_words(path: Path | None) -> list[str]:
    text = os.environ.get('PRIVACY_WORDS', '')
    if path is not None:
        text += '\n' + path.read_text(encoding='utf-8')
    words = sorted({line.strip().casefold() for line in text.splitlines() if line.strip()})
    # Short ASCII words would match ordinary text; a two-letter name in another script would not.
    if any(len(word) < (3 if word.isascii() else 2) for word in words):
        raise SystemExit('a private word must be at least 3 characters (2 outside ASCII)')
    return words


def problems(name: str, data: bytes, words: list[str]) -> list[str]:
    """What is wrong with one record, as 'name:line: kind', never the value itself."""
    found = []
    try:
        text = data.decode('utf-8')
    except UnicodeDecodeError:
        return [f'{name}: not UTF-8 text']
    try:
        inspect_text(name, data)
    except ValueError as error:
        found.append(f'{name}: {str(error).split(" in ")[0]}')

    def line(position):
        return text.count('\n', 0, position) + 1

    for kind, pattern in CHECKS:
        for match in pattern.finditer(text):
            found.append(f'{name}:{line(match.start())}: {kind}')
    for match in EMAIL.finditer(text):
        if not match.group(1).casefold().endswith(EXAMPLE_DOMAINS):
            found.append(f'{name}:{line(match.start())}: an email address')
    for match in LOGIN.finditer(text):
        if match.group(1) not in PLACEHOLDER_ACCOUNTS or match.group(2) not in PLACEHOLDER_ACCOUNTS | {'host-a', 'localhost'}:
            found.append(f'{name}:{line(match.start())}: an account at a host')
    for match in UID.finditer(text):
        if int(match.group(1)) not in PLACEHOLDER_UIDS:
            found.append(f'{name}:{line(match.start())}: a user ID')
    for match in LS_OWNER.finditer(text):
        if match.group(1) not in PLACEHOLDER_ACCOUNTS or match.group(2) not in PLACEHOLDER_ACCOUNTS:
            found.append(f'{name}:{line(match.start())}: a file owner')
    for match in IPV6.finditer(text):
        try:
            address = ipaddress.IPv6Address(match.group(0))
        except ValueError:
            continue
        if not (address.is_loopback or address.is_unspecified
                or address in ipaddress.IPv6Network('2001:db8::/32')):
            found.append(f'{name}:{line(match.start())}: an IPv6 address')
    folded = text.casefold()
    for index, word in enumerate(words):
        position = folded.find(word)
        if position >= 0:
            found.append(f'{name}:{line(position)}: private word {index + 1} of the list')
    return sorted(set(found))


def records(directory: Path) -> dict[str, bytes]:
    """gates.json and evidence/* of a candidate directory, refusing anything that is not a file."""
    files = {'gates.json': directory / 'gates.json'}
    evidence = directory / 'evidence'
    if evidence.is_symlink() or not evidence.is_dir():
        raise SystemExit('the candidate has no evidence directory')
    for path in sorted(evidence.iterdir()):
        files['evidence/' + path.name] = path
    out = {}
    for name, path in files.items():
        if not EVIDENCE_NAME.match(name) and name != 'gates.json':
            raise SystemExit(f'{name}: not a plain evidence file name')
        if path.is_symlink() or not path.is_file():
            raise SystemExit(f'{name}: not a regular file')
        out[name] = path.read_bytes()
    limits(out)
    return out


def limits(files: dict[str, bytes]) -> None:
    if len(files) > MAX_FILES or sum(map(len, files.values())) > MAX_TOTAL_BYTES:
        raise SystemExit('the records are too many or too large')
    for name, data in files.items():
        if len(data) > MAX_FILE_BYTES:
            raise SystemExit(f'{name}: larger than {MAX_FILE_BYTES} bytes')


def check(files: dict[str, bytes], words: list[str]) -> None:
    gates = json.loads(files['gates.json'])
    named = {item['path'] for gate in gates['required_gates'] for item in gate.get('evidence', [])}
    if named != set(files) - {'gates.json'}:
        raise SystemExit('the evidence files are not exactly the ones gates.json names')
    found = [problem for name, data in sorted(files.items()) for problem in problems(name, data, words)]
    if found:
        print('\n'.join(found), file=sys.stderr)
        raise SystemExit(f'privacy check failed: {len(found)} finding(s); nothing was packed or accepted')


def pack(files: dict[str, bytes]) -> bytes:
    """One tar with fixed metadata, so the same records always give the same sha256."""
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode='w', format=tarfile.USTAR_FORMAT) as archive:
        for name, data in sorted(files.items()):
            info = tarfile.TarInfo(name)
            info.size, info.mode, info.mtime = len(data), 0o644, 0
            info.uid = info.gid = 0
            info.uname = info.gname = ''
            archive.addfile(info, io.BytesIO(data))
    return stream.getvalue()


def unpack(tar: Path) -> dict[str, bytes]:
    files = {}
    with tarfile.open(tar, mode='r:') as archive:
        for item in archive.getmembers():
            if not item.isfile() or (item.name != 'gates.json' and not EVIDENCE_NAME.match(item.name)):
                raise SystemExit('the evidence tar holds something other than gates.json and evidence files')
            if item.name in files or item.size > MAX_FILE_BYTES:
                raise SystemExit(f'{item.name}: repeated or too large')
            files[item.name] = archive.extractfile(item).read()
    if 'gates.json' not in files:
        raise SystemExit('the evidence tar has no gates.json')
    limits(files)
    return files


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--private-words', type=Path, help='a file with one private word per line')
    commands = parser.add_subparsers(dest='command', required=True)
    for name in ('check', 'pack'):
        command = commands.add_parser(name)
        command.add_argument('candidate', type=Path, help='directory holding gates.json and evidence/')
        if name == 'pack':
            command.add_argument('--out', type=Path, required=True)
    command = commands.add_parser('unpack')
    command.add_argument('tar', type=Path)
    command.add_argument('candidate', type=Path, help='the build run\'s candidate directory')
    command.add_argument('--sha256', required=True)
    args = parser.parse_args()
    words = private_words(args.private_words)
    if not words:
        raise SystemExit('no private words: pass --private-words or set PRIVACY_WORDS')
    if args.command == 'unpack':
        if not re.fullmatch(r'[0-9a-f]{64}', args.sha256):
            raise SystemExit('--sha256 must be 64 lowercase hexadecimal digits')
        if hashlib.sha256(args.tar.read_bytes()).hexdigest() != args.sha256:
            raise SystemExit('the evidence tar does not match the given sha256')
        files = unpack(args.tar)
        check(files, words)
        evidence = args.candidate / 'evidence'
        if evidence.exists():
            raise SystemExit('the candidate already has evidence')
        evidence.mkdir()
        for name, data in files.items():
            (args.candidate / name).write_bytes(data)
        print(f'took gates.json and {len(files) - 1} evidence files')
        return
    files = records(args.candidate)
    check(files, words)
    if args.command == 'pack':
        data = pack(files)
        with args.out.open('xb') as stream:
            stream.write(data)
        print(f'{hashlib.sha256(data).hexdigest()}  {args.out.name}')
    else:
        print(f'privacy check passed for gates.json and {len(files) - 1} evidence files')


if __name__ == '__main__':
    main()
