#!/usr/bin/env python3
"""Aggregate benchmark JSON dumps into bench/RESULTS.md."""
import json
import math
import os
import platform
import subprocess
import sys
from collections import defaultdict

OPS = ['matching_outer', 'matching_middle', 'surrounding_deep',
       'highlight', 'motion_unmatched']


def load(path):
    with open(path) as fh:
        return json.load(fh)


def cpu_model():
    try:
        out = subprocess.run(
            ['sh', '-c',
             "grep -m1 'model name' /proc/cpuinfo | cut -d: -f2"],
            capture_output=True, text=True, timeout=10)
        return out.stdout.strip() or platform.processor()
    except Exception:
        return platform.processor()


def index(payload, expected_engine):
    if payload['engine'] != expected_engine:
        raise ValueError(f'expected {expected_engine} results')
    data = {}
    for row in payload['results']:
        key = row['file'], row['op']
        times = [row[k] for k in ('min', 'median', 'p95', 'max')]
        if key in data or type(row['iters']) is not int or row['iters'] < 1 or sorted(times) != times or not all(
                math.isfinite(t) and t > 0 for t in times):
            raise ValueError(f'invalid or duplicate measurement for {key}')
        if 'delimiters' in row and (type(row['delimiters']) is not int or row['delimiters'] < 0):
            raise ValueError(f'invalid delimiter count for {key}')
        data[key] = row
    if not data:
        raise ValueError('empty benchmark results')
    return data


def table(file, ops, rs, orig, speedups=None):
    counts = any('delimiters' in rs[file, op] for op in ops)
    column = ' Delimiters |' if counts else ''
    rows = [
        f'| Operation |{column} vim-matchup median (ms) | Rust median (ms) | Speedup '
        '| vim-matchup p95 (ms) | Rust p95 (ms) |',
        '|---|' + '---:|' * (6 if counts else 5),
    ]
    for op in ops:
        a, b = orig[file, op], rs[file, op]
        if a['iters'] != b['iters']:
            raise ValueError(f'iteration counts differ for {file} {op}')
        if a.get('delimiters') != b.get('delimiters'):
            raise ValueError(f'delimiter counts differ for {file} {op}')
        count = f" {a.get('delimiters', '—')} |" if counts else ''
        ratio = a['median'] / b['median']
        if speedups is not None:
            speedups[op].append(ratio)
        rows.append(
            f"| {op} |{count} {a['median']:,.4f} | {b['median']:,.4f} "
            f"| {ratio:,.1f}× | {a['p95']:,.4f} | {b['p95']:,.4f} |")
    return rows


def main():
    rs, og = map(load, sys.argv[1:3])
    rs_i, og_i = index(rs, 'rs'), index(og, 'orig')
    if rs_i.keys() != og_i.keys():
        raise ValueError('benchmark operations differ between engines')
    files = sorted({f for f, _ in rs_i})
    if set(rs_i) != {(f, op) for f in files for op in OPS}:
        raise ValueError('unexpected or incomplete classic measurements')

    nv = rs.get('nvim', {})
    nvim_ver = f"{nv.get('major')}.{nv.get('minor')}.{nv.get('patch')}" \
               + (f"-{nv.get('prerelease')}" if nv.get('prerelease') else '')

    if nv.get('build'):
        nvim_ver += '+' + nv['build']
    reference = 'vim-matchup'
    if os.environ.get('ORIG'):
        try:
            revision = subprocess.check_output(
                ['git', '-C', os.environ['ORIG'], 'rev-parse', '--short', 'HEAD'],
                stderr=subprocess.DEVNULL, text=True).strip()
            reference += f' `{revision}`'
        except (OSError, subprocess.CalledProcessError):
            pass
    out = [f"""# Classic matching benchmarks

Run `make bench` after generating the fixtures with `python3 bench/gen.py`.
Each engine runs in a separate headless Neovim process with the same buffers.
Both processes disable Tree-sitter, syntax highlighting and offscreen previews.
The driver checks the active engine on each fixture and verifies the number of
delimiters returned by every raw lookup. Both engines must agree on that count.

## Environment

- Neovim {nvim_ver} with `--clean -u NONE`
- {cpu_model()}
- {platform.system()} {platform.release()}
- Rust release build with LTO and one code generation unit
- Reference engine from {reference}

## Reading the results

- The delimiter count distinguishes a missed search (0), a starting token
  alone (1) and a complete pair (2). An em dash marks a rendering or motion
  operation that does not return a list of delimiters.
- The synthetic files contain one outer block with many sibling blocks. The outer
  pair exceeds the default 1,500-line search limit at every size. `matching_outer`
  returns just its starting token and `surrounding_deep` finds no enclosing pair.
  `matching_middle` finds a complete pair within the limit.
- These are warm measurements on unchanged text. Repeated enclosing searches
  can reuse the positions of completed siblings and previously unmatched tokens.
  The first search after an edit must check those positions again.
- The real Vim file combines Neovim runtime syntax files. Results depend on the
  installed runtime. Use `make bench-local` to time a verified 25,000-line match.
- `highlight` alternates between the middle and deep positions. `motion_unmatched`
  starts at the deep position. Both use normal timeouts, so a timed operation
  can finish without finding a match. Raw lookups have no timeout.
- Each row includes one untimed warm-up followed by 50, 30 or 6 iterations for
  the 2k, 10k and 50k synthetic files, or 3 iterations for the real file.
  With 3 or 6 iterations the 95th percentile is the slowest observation.
  Speedup divides the reference median by the Rust median.
"""]
    speedups = defaultdict(list)
    for f in files:
        out.append(f'## {f}')
        out.append('')
        out.extend(table(f, OPS, rs_i, og_i, speedups))
        out.append('')

    out.extend(['## Geometric mean of median ratios across files', '',
                '| Operation | Speedup |', '|---|---:|'])
    for op in OPS:
        values = speedups[op]
        mean = math.exp(sum(math.log(s) for s in values) / len(values))
        out.append(f'| {op} | {mean:,.1f}× |')
    print('\n'.join(out))


if __name__ == '__main__':
    sys.exit(main())
