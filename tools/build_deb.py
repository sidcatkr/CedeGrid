#!/usr/bin/env python3
"""Build the cedegrid and cedegrid-system Debian packages from a built binary (005 FR-033)."""
import argparse
import re
import shutil
import subprocess
import tarfile
import tempfile
from pathlib import Path

MAINTAINER = 'CedeGrid <noreply@cedegrid.invalid>'
# The notices each CLI archive carries; the packages ship the same text.
NOTICE_FILES = ('LICENSE', 'NOTICE', 'THIRD_PARTY_NOTICES.md')

# Package file -> (path in the package, mode). Apart from the license and notices under
# usr/share/doc, which the Apache and MIT terms require, nothing else is installed (FR-034).
SYSTEM_FILES = {
    'cedegrid-broker.socket': ('usr/lib/systemd/system/cedegrid-broker.socket', 0o644),
    'cedegrid-broker.service': ('usr/lib/systemd/system/cedegrid-broker.service', 0o644),
    'cedegrid.slice': ('usr/lib/systemd/system/cedegrid.slice', 0o644),
    'cedegrid_idle.slice': ('usr/lib/systemd/system/cedegrid_idle.slice', 0o644),
    'cedegrid-system.sysusers': ('usr/lib/sysusers.d/cedegrid-system.conf', 0o644),
}
SCRIPTS = ('postinst', 'prerm', 'postrm')


def control(package, version, arch, depends, description):
    return (
        f'Package: {package}\n'
        f'Version: {version}\n'
        f'Architecture: {arch}\n'
        f'Maintainer: {MAINTAINER}\n'
        f'Depends: {depends}\n'
        'Section: admin\n'
        'Priority: optional\n'
        f'Description: {description}\n'
    )


def place(root, relative, source, mode):
    target = root / relative
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, target)
    target.chmod(mode)


def place_text(root, relative, data):
    target = root / relative
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(data)
    target.chmod(0o644)


def copyright_file(notices):
    """debian/copyright in the machine-readable format, with the full Apache-2.0 text.

    The holder line comes from NOTICE, so the two never disagree.
    """
    holders = re.findall(r'^Copyright (.+?)\.?$', notices['NOTICE'].decode(), re.MULTILINE)
    if len(holders) != 1:
        raise ValueError('NOTICE must name the copyright holders on one Copyright line')
    license_text = notices['LICENSE'].decode()
    body = '\n'.join(' ' + line if line.strip() else ' .' for line in license_text.strip().splitlines())
    return (
        'Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/\n'
        'Upstream-Name: cedegrid\n'
        '\n'
        'Files: *\n'
        f'Copyright: {holders[0]}\n'
        'License: Apache-2.0\n'
        'Comment: The licenses and notices of the libraries compiled into the binary are in\n'
        ' /usr/share/doc/cedegrid/THIRD_PARTY_NOTICES.md.\n'
        '\n'
        'License: Apache-2.0\n'
        f'{body}\n'
    ).encode()


def place_notices(root, package, notices, names):
    doc = f'usr/share/doc/{package}'
    place_text(root, f'{doc}/copyright', copyright_file(notices))
    for name in names:
        place_text(root, f'{doc}/{name}', notices[name])


def release_notices(archive, binary):
    """LICENSE, NOTICE and THIRD_PARTY_NOTICES.md from the CLI archive that holds this binary."""
    found = {}
    with tarfile.open(archive) as stream:
        for item in stream.getmembers():
            name = Path(item.name).name
            if item.isfile() and name in NOTICE_FILES + ('cedegrid',):
                found[name] = stream.extractfile(item).read()
    if found.get('cedegrid') != Path(binary).read_bytes():
        raise ValueError(f'{Path(archive).name} holds a different binary than the one packaged')
    missing = [name for name in NOTICE_FILES if name not in found]
    if missing:
        raise ValueError(f'{Path(archive).name} lacks {", ".join(missing)}')
    return {name: found[name] for name in NOTICE_FILES}


def write_control(root, text):
    target = root / 'DEBIAN' / 'control'
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text)
    target.chmod(0o644)


def glibc_floor(binary):
    """The newest GLIBC symbol version the binary names; 2.35 at least (the project's floor)."""
    versions = [int(minor) for minor in re.findall(rb'GLIBC_2\.(\d+)', Path(binary).read_bytes())]
    return f'2.{max(versions + [35])}'


def fix_directories(root):
    # dpkg records directory modes too; the build host's umask must not leak into them.
    for path in root.rglob('*'):
        if path.is_dir():
            path.chmod(0o755)
    root.chmod(0o755)


def stage_cli(root, binary, version, arch, notices):
    place(root, 'usr/bin/cedegrid', binary, 0o755)
    place_notices(root, 'cedegrid', notices, ('NOTICE', 'THIRD_PARTY_NOTICES.md'))
    write_control(root, control(
        'cedegrid', version, arch, f'libc6 (>= {glibc_floor(binary)})',
        'resource manager for shared Linux servers'))
    fix_directories(root)


def stage_system(root, packaging, version, arch, notices):
    for name, (relative, mode) in SYSTEM_FILES.items():
        place(root, relative, packaging / name, mode)
    place_notices(root, 'cedegrid-system', notices, ('NOTICE',))
    for script in SCRIPTS:
        place(root, f'DEBIAN/{script}', packaging / script, 0o755)
    write_control(root, control(
        'cedegrid-system', version, arch, f'cedegrid (= {version}), systemd (>= 249)',
        'root broker that gives cedegrid group members System mode'))
    fix_directories(root)


def build(root, output, name):
    target = output / name
    # xz, which Python's tarfile reads, so the release check can hash the packaged binary.
    subprocess.run(['dpkg-deb', '--root-owner-group', '-Zxz', '--build', str(root), str(target)],
                   check=True)
    return target


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', required=True, type=Path)
    parser.add_argument('--standalone', required=True, type=Path,
                        help='the CLI archive of the same binary, whose notices the packages ship')
    parser.add_argument('--packaging', required=True, type=Path)
    parser.add_argument('--version', required=True)
    parser.add_argument('--arch', required=True, choices=['amd64', 'arm64'])
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    notices = release_notices(args.standalone, args.binary)
    args.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as work:
        work = Path(work)
        stage_cli(work / 'cli', args.binary, args.version, args.arch, notices)
        stage_system(work / 'system', args.packaging, args.version, args.arch, notices)
        for path in (
            build(work / 'cli', args.output, f'cedegrid_{args.version}_{args.arch}.deb'),
            build(work / 'system', args.output,
                  f'cedegrid-system_{args.version}_{args.arch}.deb'),
        ):
            print(path)


if __name__ == '__main__':
    main()
