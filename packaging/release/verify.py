"""Check a Farwing distribution and its companion Linux archive without extracting them."""
import argparse
import hashlib
import io
import struct
import tarfile
import zipfile
from pathlib import Path

from build import VERSION, root


def check_files(files, names):
    if set(files) != {*names, 'SHA256SUMS.txt'}:
        raise ValueError(f'unexpected package contents: {list(files)}')
    expected = {f'{hashlib.sha256(files[name]).hexdigest()}  {name}' for name in names}
    lines = files['SHA256SUMS.txt'].decode().splitlines()
    if len(lines) != len(names) or set(lines) != expected:
        raise ValueError('SHA256SUMS.txt does not match the archived files')


def check_windows(data):
    pe = struct.unpack_from('<I', data, 60)[0]
    if data[:2] != b'MZ' or data[pe:pe + 6] != b'PE\0\0\x64\x86':
        raise ValueError('expected a Windows x86_64 executable')


def check_linux(data, machine):
    if data[:6] != b'\x7fELF\x02\x01' or struct.unpack_from('<H', data, 18)[0] != machine:
        raise ValueError('unexpected Linux executable architecture')
    offset = struct.unpack_from('<Q', data, 32)[0]
    size, count = struct.unpack_from('<HH', data, 54)
    for i in range(count):
        kind, _, start, _, _, length = struct.unpack_from('<IIQQQQ', data, offset + size * i)
        if kind == 3:  # PT_INTERP
            raise ValueError('Linux server requires a dynamic loader')
        if kind == 2:  # PT_DYNAMIC in a static PIE must not list DT_NEEDED libraries.
            for tag, _ in struct.iter_unpack('<qQ', data[start:start + length]):
                if not tag:
                    break
                if tag == 1:
                    raise ValueError('Linux server requires shared libraries')


def verify(path, version, web):
    top = f'Farwing-{version}/'
    client = f'client/Farwing-v{version}-windows-x86_64.exe'
    windows = 'server/windows/farwing-server.exe'
    folder = f'farwing-server-{version}-linux'
    archive = f'server/{folder}.tar.gz'
    with zipfile.ZipFile(path) as package:
        files = {item.filename.removeprefix(top): package.read(item) for item in package.infolist()}
        if len(files) != len(package.infolist()) or any(not n.startswith(top) for n in package.namelist()):
            raise ValueError('duplicate or misplaced ZIP entries')
    check_files(files, [client, windows, archive, 'client/收集日志.ps1', 'docs/client-usage.md',
                        'README.md', 'GUIDE.md', '测试清单.md'])
    check_windows(files[client])
    check_windows(files[windows])
    if f'"version":"{version}"'.encode() not in files[client]:
        raise ValueError('launcher manifest version mismatch')
    if files[archive] != path.with_name(f'{folder}.tar.gz').read_bytes():
        raise ValueError('standalone and embedded Linux archives differ')

    linux = {}
    with tarfile.open(fileobj=io.BytesIO(files[archive]), mode='r:gz') as tar:
        for item in tar:
            if item.isdir():
                continue
            name = item.name.removeprefix(folder + '/')
            if not item.isfile() or name == item.name or name in linux:
                raise ValueError(f'unexpected TAR entry: {item.name}')
            if (name == 'install.sh' or name.endswith('/farwing-server')) and item.mode != 0o755:
                raise ValueError(f'invalid executable mode: {name}')
            linux[name] = tar.extractfile(item).read()
    x64, arm = 'x86_64/farwing-server', 'aarch64/farwing-server'
    check_files(linux, [x64, arm, 'install.sh', 'farwing-server.service', 'README.md'])
    check_linux(linux[x64], 62)
    check_linux(linux[arm], 183)

    servers = (files[windows], linux[x64], linux[arm])
    if any(f'web-{version}'.encode() not in binary for binary in servers):
        raise ValueError('server missing the matching web client')
    if web:
        assets = [p for p in web.rglob('*') if p.is_file()]
        if web / 'index.html' not in assets:
            raise ValueError('web build has no index.html')
        for asset in [root / 'server/emoji/emoji.pack', *assets]:
            data = asset.read_bytes()
            if not data or any(data not in binary for binary in servers):
                raise ValueError(f'server missing {asset.name}')
    print(f'{path.name} verified: Windows x64, Linux x64 and arm64, web console and both SHA-256 lists')


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('package', type=Path)
    parser.add_argument('--web', type=Path, help='also compare embedded assets with the web build')
    args = parser.parse_args()
    verify(args.package, VERSION, args.web)
