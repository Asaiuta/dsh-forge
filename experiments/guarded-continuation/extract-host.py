"""Copy the installed host's declared dependency closure into a NEW isolated directory."""
import hashlib
import json
from pathlib import Path, PurePosixPath
import struct
import sys

source, destination = map(Path, sys.argv[1:3])
if destination.exists():
    raise SystemExit('Destination must be new; existing host copies are never overwritten')
seeds = ['@deepseek-ai/' + name for name in [
    'cordis', 'dsh-tools', 'dsh-tool-executor-native', 'dsh-tool-executor-ptc',
    'dsh-ptc-runtime-node', 'dsh-subprocess-local', 'dsh-fs-local',
    'dsh-fs-sandbox', 'dsh-fs-observation-policy', 'dsh-sandbox-policy', 'dsh-sandbox-local',
]]
before = source.stat()
with source.open('rb') as original:
    source_hash = hashlib.file_digest(original, 'sha256').hexdigest()
with source.open('rb') as archive:
    header = archive.read(16)
    data_offset = 8 + struct.unpack_from('<I', header, 4)[0]
    json_size = struct.unpack_from('<I', header, 12)[0]
    assert 0 < json_size < 32 * 1024 * 1024
    tree = json.loads(archive.read(json_size))

    def lookup(name):
        node = tree
        for part in PurePosixPath(name).parts:
            node = node.get('files', {}).get(part, {})
        return node

    def read(name, node):
        assert not node.get('link'), f'Archive link refused: {name}'
        size = int(node['size'])
        assert 0 <= size <= 64 * 1024 * 1024
        if node.get('unpacked'):
            unpacked = Path(str(source) + '.unpacked').resolve()
            file = unpacked.joinpath(*PurePosixPath(name).parts).resolve()
            assert file.is_relative_to(unpacked)
            data = file.read_bytes()
        else:
            offset = data_offset + int(node['offset'])
            assert data_offset <= offset <= before.st_size and offset + size <= before.st_size
            archive.seek(offset)
            data = archive.read(size)
        assert len(data) == size
        return data

    packages, missing, queue = {}, set(), list(seeds)
    while queue:
        name = queue.pop()
        if name in packages or name in missing:
            continue
        parts = PurePosixPath(name).parts
        assert len(parts) in (1, 2) and all(p not in ('..', '.') and ':' not in p and '\\' not in p for p in parts)
        relative = 'node_modules/' + name + '/package.json'
        node = lookup(relative)
        if not node:
            missing.add(name)
            continue
        package = json.loads(read(relative, node))
        packages[name] = package
        for field in ['dependencies', 'peerDependencies', 'optionalDependencies']:
            queue.extend(package.get(field, {}))
    assert not set(seeds).intersection(missing), sorted(set(seeds).intersection(missing))
    listing = []

    def visit(node, prefix):
        for name, entry in node.get('files', {}).items():
            assert name and name not in ('.', '..') and not any(c in name for c in '/\\:')
            relative = prefix + '/' + name
            assert not entry.get('link'), relative
            if 'files' in entry:
                visit(entry, relative)
            else:
                listing.append((relative, entry))

    for name in sorted(packages):
        visit(lookup('node_modules/' + name), 'node_modules/' + name)
    total = sum(int(entry['size']) for _, entry in listing)
    assert len(listing) < 100000 and total < 512 * 1024 * 1024
    destination.mkdir(parents=True)
    root = destination.resolve()
    records = []
    for name, entry in listing:
        output = root.joinpath(*PurePosixPath(name).parts).resolve()
        assert output.is_relative_to(root)
        data = read(name, entry)
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_bytes(data)
        records.append({'path': name, 'bytes': len(data), 'sha256': hashlib.sha256(data).hexdigest()})
    after = source.stat()
    assert (before.st_size, before.st_mtime_ns) == (after.st_size, after.st_mtime_ns), 'Installed archive changed during extraction'
    manifest = {'source': str(source.resolve()), 'sourceSha256': source_hash, 'sourceBytes': before.st_size,
                'sourceMtimeNs': before.st_mtime_ns, 'packages': {k: v['version'] for k, v in sorted(packages.items())},
                'missingOptionalOrPeerPackages': sorted(missing), 'entries': records}
    (root / 'manifest.json').write_text(json.dumps(manifest, indent=2), encoding='utf-8')
    print(json.dumps({'packages': len(packages), 'files': len(records), 'bytes': total, 'sourceSha256': source_hash, 'destination': str(root)}))
