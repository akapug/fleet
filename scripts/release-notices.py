"""Emit the release notices on stdout. Used only for packaging, not installation."""

import json
from pathlib import Path
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parent.parent
RUST = ROOT / 'rust'
EXTRA = ROOT / 'scripts/release-licenses'
REGISTRY = 'registry+https://github.com/rust-lang/crates.io-index'

# Explicit choices, not a best-effort SPDX parser. MIT, BSD and Apache 2 allow
# redistribution under AGPLv3 with notices retained. Unicode is cumulative.
# Review any change to the alternatives or obligations before admitting it.
CHOICES = {
    'MIT': ('MIT',),
    'MIT/Apache-2.0': ('MIT',),
    'Apache-2.0 OR MIT': ('MIT',),
    'Apache-2.0 OR ISC OR MIT': ('MIT',),
    'Apache-2.0 AND ISC': ('Apache-2.0', 'ISC'),
    'ISC': ('ISC',),
    'MIT OR Apache-2.0': ('MIT',),
    'MIT OR Apache-2.0 OR BSD-1-Clause': ('MIT',),
    'BSD-2-Clause OR Apache-2.0 OR MIT': ('MIT',),
    'Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT': ('MIT',),
    'MIT OR Apache-2.0 OR Zlib': ('MIT',),
    'MIT OR Zlib OR Apache-2.0': ('MIT',),
    '0BSD OR MIT OR Apache-2.0': ('MIT',),
    'Zlib OR Apache-2.0 OR MIT': ('MIT',),
    'Unlicense OR MIT': ('MIT',),
    '(MIT OR Apache-2.0) AND Unicode-3.0': ('MIT', 'Unicode-3.0'),
    'BSD-2-Clause': ('BSD-2-Clause',),
    'BSD-3-Clause': ('BSD-3-Clause',),
    'CC0-1.0 OR Apache-2.0 OR Apache-2.0 WITH LLVM-exception': ('Apache-2.0',),
    'CC0-1.0 OR MIT-0 OR Apache-2.0': ('Apache-2.0',),
}
FILES = {
    'MIT': ('LICENSE-MIT', 'LICENSE-MIT.md', 'license-mit', 'LICENSE'),
    'BSD-2-Clause': ('LICENSE',),
    'BSD-3-Clause': ('LICENSE',),
    'Apache-2.0': ('LICENSE-APACHE', 'LICENSE_A2', 'LICENSE-BoringSSL'),
    'ISC': ('LICENSE-ISC', 'LICENSE-other-bits', 'LICENSE', 'LICENSE.txt'),
    'Unicode-3.0': ('LICENSE-UNICODE',),
}
MARKERS = {
    'MIT': ('Permission is hereby granted', 'THE SOFTWARE'),
    'BSD-2-Clause': ('Redistribution and use', 'POSSIBILITY OF SUCH DAMAGE'),
    'BSD-3-Clause': ('Redistribution and use', 'POSSIBILITY OF SUCH DAMAGE'),
    'Apache-2.0': ('Apache License', 'END OF TERMS AND CONDITIONS'),
    'ISC': ('Permission to use, copy, modify, and/or distribute this software', 'THE SOFTWARE IS PROVIDED "AS IS"'),
    'Unicode-3.0': ('UNICODE LICENSE V3', 'authorization of the copyright holder'),
}


def manifest(path):
    with path.open('rb') as f:
        return tomllib.load(f)


def sources():
    # The development mirror is omitted from the public tree. Ask Cargo where
    # it resolved precisely the same locked crates there, never guess a cache.
    if (RUST / 'vendor').is_dir():
        manifests = (RUST / 'vendor').glob('*/Cargo.toml')
    else:
        doc = json.loads(subprocess.check_output(
            ['cargo', 'metadata', '--locked', '--format-version', '1'], cwd=RUST))
        manifests = (Path(p['manifest_path']) for p in doc['packages'] if p['source'] == REGISTRY)
    result = {}
    for path in manifests:
        p = manifest(path)['package']
        key = p['name'], p['version']
        if key in result:
            raise ValueError(f'duplicate crate source: {key}')
        result[key] = path.parent
    return result


def read(path, markers=()):
    if path.is_symlink() or not path.is_file():
        raise ValueError(f'missing license text: {path}')
    text = path.read_text(encoding='utf-8')
    flat = ' '.join(text.lower().split())
    if not flat or any(m.lower() not in flat for m in markers):
        raise ValueError(f'incomplete license text: {path}')
    # Decorative '=' rulers resemble merge conflicts in a checked-in file.
    lines = (line.rstrip() for line in text.splitlines())
    return '\n'.join('-' * len(line) if line.startswith('=======') and not line.strip('=') else line
                     for line in lines).rstrip('\n')


def license_text(folder, kind, label):
    for name in FILES[kind]:
        path = folder / name
        if path.exists():
            return read(path, MARKERS[kind])
    raise ValueError(f'{label}: missing {kind} license text')


def generate():
    locked = manifest(RUST / 'Cargo.lock')['package']
    registry = sources()
    # Group identical texts, retaining every package/version and attribution.
    texts = {}
    index = []
    for p in sorted(locked, key=lambda p: (p['name'], p['version'])):
        name, version = p['name'], p['version']
        label = f'{name} {version}'
        if p.get('source') == REGISTRY:
            folder = registry.get((name, version))
            if not folder:
                raise ValueError(f'{label}: locked crate source not found')
        elif 'source' not in p and name in ('rquickjs-sys', 'serde_json'):
            folder = RUST / 'patched' / name
        elif 'source' not in p and name.startswith(('fleetd-', 'fleetc-')):
            own = manifest(RUST / 'crates' / name / 'Cargo.toml')['package']
            if own['name'] == name and own['license'] == {'workspace': True}:
                continue
            raise ValueError(f'{label}: review workspace license')
        else:
            raise ValueError(f'{label}: unreviewed source')
        crate = manifest(folder / 'Cargo.toml')['package']
        if (crate['name'], crate['version']) != (name, version):
            raise ValueError(f'{label}: source does not match Cargo.lock')
        declared = crate.get('license')
        if declared not in CHOICES:
            raise ValueError(f'{label}: unreviewed license {declared!r}')
        chosen = CHOICES[declared]
        index.append(f'{label}: {declared} -> {" AND ".join(chosen)}')
        for kind in chosen:
            text = license_text(folder, kind, label)
            texts.setdefault(text, []).append(f'{label} ({kind})')
        for path in sorted(folder.iterdir()):
            if path.name.upper().startswith(('COPYRIGHT', 'NOTICE', 'COPYING')):
                texts.setdefault(read(path), []).append(f'{label} ({path.name})')
    if not index:
        raise ValueError('no third-party crates in Cargo.lock')
    parts = ['Fleet third-party licenses\n\nFleet itself is licensed under AGPL-3.0-only (see LICENSE).\n'
             'This inventory includes all locked third-party crates, even build, test and platform dependencies.\n'
             'Each line gives the declared terms and the license(s) selected for this distribution.\n\n' + '\n'.join(index)]
    # Keep the attribution with independently reviewed coordinates in its own
    # stable input. Still prove it against the locked source on every pack.
    arrayref = None
    for text, labels in texts.items():
        section = '\n'.join(labels) + '\n\n' + text
        if labels == ['arrayref 0.3.9 (BSD-2-Clause)']:
            arrayref = section
        else:
            parts.append(section)
    if not arrayref or arrayref != read(EXTRA / 'arrayref-0.3.9'):
        raise ValueError('review the arrayref attribution against the locked source')
    parts.append('QuickJS (quickjs-ng, MIT, modified)\n\n' + read(
        RUST / 'patched/rquickjs-sys/quickjs/LICENSE', MARKERS['MIT']))
    separator = '\n\n' + '-' * 72 + '\n\n'
    crates = separator.join(parts) + '\n'
    if sys.argv[1:] == ['--crates']:
        return crates
    if sys.argv[1:]:
        raise ValueError('expected no arguments or --crates')
    if (EXTRA / 'crates').is_symlink() or (EXTRA / 'crates').read_bytes() != crates.encode('utf-8'):
        raise ValueError('locked notices differ from scripts/release-licenses/crates')
    parts.append(arrayref)
    if ('libsqlite3-sys', '0.30.1') not in {(p['name'], p['version']) for p in locked}:
        raise ValueError('review the bundled SQLite version and its notice')
    parts.append(read(EXTRA / 'sqlite-3.46.0', ['author disclaims copyright']))
    # Source ports from sig-v2 (sig-cv/sig-state) are compiled into fleet binaries;
    # the ported sections carry the same attribution in their module headers.
    parts.append(read(EXTRA / 'sig-v2-ports', ['Copyright', 'Permission is hereby granted']))
    # The console's speech net (console_voice_silero.js and its weights) ships inside fleetd.
    parts.append(read(EXTRA / 'silero-vad-6.3', ['Copyright', 'Permission is hereby granted']))
    # A compiler pin change must not silently keep the previous runtime terms.
    versions = read(ROOT / 'scripts/release-built-with').splitlines()
    for prefix, component in [('musl ', 'musl'), ('go version go', 'go'), ('rustc ', 'rust-std')]:
        pins = [line[len(prefix):].split()[0] for line in versions if line.startswith(prefix)]
        if len(pins) != 1:
            raise ValueError(f'missing or ambiguous version for {component}')
        parts.append(read(EXTRA / f'{component}-{pins[0]}', ['Copyright']))
    return separator.join(parts) + '\n'


if __name__ == '__main__':
    try:
        sys.stdout.buffer.write(generate().encode('utf-8'))
    except (ValueError, OSError, KeyError, subprocess.CalledProcessError) as error:
        sys.exit(f'THIRD-PARTY-LICENSES: {error}')
