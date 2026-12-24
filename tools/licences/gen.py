"""Writes THIRD-PARTY.md: whose work is in GH.OS.T, and under which licences.

    python tools/licences/gen.py

Run it after dependencies, ported drivers or firmware changed, and before a release (after
tools/build.ps1, which fetches the firmware's licences). Crates come from cargo; the copyright
lines of ported drivers from the comments at their top.
"""
import glob, os, re, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
HERE = os.path.join(ROOT, 'tools', 'licences')
MIT = '''Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
associated documentation files (the "Software"), to deal in the Software without restriction,
including without limitation the rights to use, copy, modify, merge, publish, distribute,
sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT
OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
'''
# Drivers written after others' code: what they are, whose, under which licence, and the files
# that carry the copyright lines.
PORTED = [
    ('Realtek RTL8188E and RTL8192C/E Wi-Fi', "FreeBSD's rtwn(4)", 'ISC, and BSD-2-Clause for the parts by Kevin Lo from 2017', ['rtl8188e.rs', 'rtl8192/*.rs']),
    ('Ralink RT2800 family Wi-Fi', "OpenBSD's run(4)", 'ISC', ['rt2800/*.rs']),
    ('MediaTek MT7601U Wi-Fi', "OpenBSD's mtw(4)", 'ISC', ['mt7601u/*.rs']),
    ('Atheros AR9271 Wi-Fi', "OpenBSD's athn(4)", 'ISC', ['ar9271/*.rs']),
    ('Realtek card readers', "OpenBSD's rtsx(4)", 'ISC', ['rtsx.rs']),
    ('Realtek RTL8821C, 8822B, 8821A, 8812A and 8814A Wi-Fi', "Linux's rtw88 (its BSD-3-Clause option)", 'BSD-3-Clause', ['rtw88/*.rs']),
    ('MediaTek MT7612U and MT7921AU Wi-Fi', "Linux's mt76", 'BSD-3-Clause-Clear', ['mt7612u/*.rs', 'mt7921u/*.rs']),
]


def read(path):
    return open(path, encoding='utf-8', errors='replace').read().replace('\r\n', '\n').strip('\ufeff')


def copyright_lines(text):
    out = []
    for line in text.split('\n'):
        line = re.sub(r'^[\s/!*#;]+', '', line).strip()
        if re.match(r'(\(c\) |©|copyright\b.*(\d{4}|\(c\)|©|contributors|authors|developers|project))', line, re.I) and not re.search('notice|holder', line, re.I) and line not in out:
            out.append(line)
    return out


def block(text):
    return '```\n' + text.strip('\n') + '\n```\n'


def licence_files(folder):
    names = [n for n in os.listdir(folder) if re.match(r'(licen[cs]e|copying|copyright|unlicense)', n, re.I)]
    return {n: read(os.path.join(folder, n)) for n in sorted(names) if os.path.isfile(os.path.join(folder, n))}


def crates():
    tree = subprocess.run(['cargo', 'tree', '-e', 'normal', '--target', 'x86_64-unknown-uefi', '--prefix', 'none', '-f', '{p}|{l}|{r}'],
                          cwd=os.path.join(ROOT, 'kernel'), capture_output=True, text=True, check=True).stdout
    home = os.environ.get('CARGO_HOME', os.path.join(os.path.expanduser('~'), '.cargo'))
    found = {}
    for line in tree.splitlines():
        package, licence, repo = line.replace(' (*)', '').split('|')
        name, version = package.split()[:2]
        if name in ('ghost', 'ghost-tor'):
            continue
        version = version.lstrip('v')
        folder = os.path.join(ROOT, 'libs', name)
        vendored = os.path.isdir(folder)
        if not vendored:
            folder = (glob.glob(os.path.join(home, 'registry', 'src', '*', f'{name}-{version}')) or [''])[0]
        if not os.path.isdir(folder):
            sys.exit(f'the source of {name} {version} is missing')
        found[name, version] = (licence, repo, folder, vendored)
    return sorted(found.items())


def main():
    out = ['# Third-party code in GH.OS.T\n',
           'GH.OS.T itself is under the MIT licence (see [LICENSE](LICENSE)). It contains or was written after the\nwork of others, listed here with their licences. This file is written by `tools/licences/gen.py`.\n',
           '## Drivers written after other systems\' drivers\n']
    for what, whose, licence, files in PORTED:
        lines = []
        for pattern in files:
            for path in sorted(glob.glob(os.path.join(ROOT, 'kernel', 'src', 'drivers', *pattern.split('/')))):
                lines += [l for l in copyright_lines('\n'.join(read(path).split('\n')[:60])) if l not in lines]
        if whose.startswith("Linux's rtw88"):
            lines = [re.sub(r'\s+', ' ', l) for l in lines]
        if not lines:
            sys.exit(f'no copyright lines for {what}')
        out.append(f'**{what}**, after {whose}, {licence}:\n\n' + block('\n'.join(lines)))
    for licence in ['ISC', 'BSD-2-Clause', 'BSD-3-Clause', 'BSD-3-Clause-Clear']:
        out.append(f'### {licence}\n\n' + block(read(os.path.join(HERE, licence + '.txt'))))

    out.append('## Rust crates\n')
    rows, mit, others = [], [], []
    for (name, version), (licence, repo, folder, vendored) in crates():
        rows.append(f'| [{name}](https://crates.io/crates/{name}) | {version}{" (changed, in `libs/" + name + "`)" if vendored else ""} | {licence} |')
        texts = licence_files(folder)
        if re.search(r'\bMIT\b', licence) and ' AND ' not in licence:
            chosen = [t for n, t in texts.items() if 'mit' in n.lower()] or list(texts.values())
            lines = [l for t in chosen for l in copyright_lines(t)]
            lines = list(dict.fromkeys(lines)) or [f'Copyright (c) the {name} authors' + (f' ({repo})' if repo else '')]
            mit.append(f'{name}: ' + '; '.join(lines))
        elif texts:
            others.append((f'{name} {version}', licence, '\n\n'.join(texts.values())))
        else:
            others.append((f'{name} {version}', licence, f'(no licence text comes with it; see {repo})'))
    mit = list(dict.fromkeys(mit))
    out.append('| Crate | Version | Licence |\n|---|---|---|\n' + '\n'.join(rows) + '\n')
    out.append('### Used under the MIT licence\n\n' + block('\n'.join(mit) + '\n\n' + MIT))
    same = {}
    for name, licence, text in others:
        same.setdefault((licence, text), []).append(name)
    for (licence, text), names in same.items():
        out.append(f'### {", ".join(names)} ({licence})\n\n' + block(text))
    out.append('The source code of `ucs2` (Mozilla Public License 2.0), which GH.OS.T uses unchanged, is at\nhttps://crates.io/crates/ucs2.\n')

    out.append('## Fonts\n\nInter and JetBrains Mono, drawn into images of their letters by `tools/fontgen`.\n')
    for f in ['Inter-LICENSE.txt', 'JetBrainsMono-OFL.txt']:
        out.append(block(read(os.path.join(ROOT, 'tools', 'fonts', f))))
    out.append('## Device firmware\n\nPrograms by the makers of Wi-Fi chips, which run on those chips, not in GH.OS.T. They come unchanged from\n[linux-firmware](https://gitlab.com/kernel-firmware/linux-firmware); `tools/firmware/firmware.txt` lists them.\n')
    for path in sorted(glob.glob(os.path.join(ROOT, 'kernel', 'firmware', 'LICENCE.*'))):
        out.append(f'### {os.path.basename(path)}\n\n' + block(read(path)))
    out.append('## Filter lists\n\n' + block(read(os.path.join(ROOT, 'kernel', 'data', 'LICENCE.easylist.txt'))))
    text = '\n'.join(out)
    open(os.path.join(ROOT, 'THIRD-PARTY.md'), 'w', encoding='utf-8', newline='\n').write(text)
    print(f'THIRD-PARTY.md: {len(text) // 1024} KiB, {len(rows)} crates')


main()
