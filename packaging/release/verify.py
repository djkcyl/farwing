"""Verify release files, including archive checksums, without extracting them."""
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


def check_windows_client(data, version):
    check_windows(data)
    if f'"version":"{version}"'.encode() not in data:
        raise ValueError('launcher manifest version mismatch')


def check_elf(data, machine):
    if data[:6] != b'\x7fELF\x02\x01' or struct.unpack_from('<H', data, 18)[0] != machine:
        raise ValueError('unexpected Linux executable architecture')


def check_linux(data, machine):
    check_elf(data, machine)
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


def read_archive(data, folder):
    files = {}
    with tarfile.open(fileobj=io.BytesIO(data), mode='r:gz') as tar:
        for item in tar:
            if item.isdir():
                continue
            name = item.name.removeprefix(folder + '/')
            if not item.isfile() or name == item.name or name in files:
                raise ValueError(f'unexpected TAR entry: {item.name}')
            if (name in ('Farwing', 'install.sh') or name.endswith('/farwing-server')) and item.mode != 0o755:
                raise ValueError(f'invalid executable mode: {name}')
            files[name] = tar.extractfile(item).read()
    return files


def linux_servers(data, folder):
    linux = read_archive(data, folder)
    x64, arm = 'x86_64/farwing-server', 'aarch64/farwing-server'
    check_files(linux, [x64, arm, 'install.sh', 'farwing-server.service', 'README.md'])
    check_linux(linux[x64], 62)
    check_linux(linux[arm], 183)
    return linux[x64], linux[arm]


def check_web(servers, version, web):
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


def verify(path, version, web):
    client_exe = f'Farwing-v{version}-windows-x86_64.exe'
    client_dir = f'Farwing-v{version}-linux-x86_64'
    server_dir = f'farwing-server-{version}-linux'
    if path.name == client_exe:
        check_windows_client(path.read_bytes(), version)
        print(f'{path.name} verified: Windows x64 desktop client')
        return
    if path.name == f'{client_dir}.tar.gz':
        files = read_archive(path.read_bytes(), client_dir)
        check_files(files, ['Farwing', 'install.sh', 'farwing.png', 'README.md', 'LICENSE',
                            'licenses/openh264-algorithms.txt'])
        check_elf(files['Farwing'], 62)
        print(f'{path.name} verified: Linux x86_64 desktop client')
        return
    if path.name == f'{server_dir}.tar.gz':
        check_web(linux_servers(path.read_bytes(), server_dir), version, web)
        print(f'{path.name} verified: Linux x86_64 and arm64 servers')
        return
    if path.name == 'farwing-server.exe':
        data = path.read_bytes()
        check_windows(data)
        check_web([data], version, web)
        print(f'{path.name} verified: Windows x64 server')
        return

    top = f'Farwing-{version}/'
    client = f'client/{client_exe}'
    windows = 'server/windows/farwing-server.exe'
    archive = f'server/{server_dir}.tar.gz'
    with zipfile.ZipFile(path) as package:
        files = {item.filename.removeprefix(top): package.read(item) for item in package.infolist()}
        if len(files) != len(package.infolist()) or any(not n.startswith(top) for n in package.namelist()):
            raise ValueError('duplicate or misplaced ZIP entries')
    check_files(files, [client, windows, archive, 'client/收集日志.ps1', 'docs/client-usage.md',
                        'README.md', 'GUIDE.md', '测试清单.md'])
    check_windows_client(files[client], version)
    check_windows(files[windows])
    # A bundle-only download has no sibling. Always verify the embedded
    # archive below, and compare both copies when distributed together.
    sibling = path.with_name(f'{server_dir}.tar.gz')
    if sibling.exists() and files[archive] != sibling.read_bytes():
        raise ValueError('standalone and embedded Linux archives differ')

    servers = linux_servers(files[archive], server_dir)
    check_web([files[windows], *servers], version, web)
    print(f'{path.name} verified: Windows x64, Linux x64 and arm64, web console and both SHA-256 lists')


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('package', type=Path)
    parser.add_argument('--web', type=Path, help='also compare embedded assets with the web build')
    args = parser.parse_args()
    verify(args.package, VERSION, args.web)
