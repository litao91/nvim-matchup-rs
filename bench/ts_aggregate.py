#!/usr/bin/env python3
"""Compare complete, paired Tree-sitter measurements from ts_run.sh."""
import math
import sys
from pathlib import Path

from aggregate import index, load, table

OPS = ['ts_current', 'ts_matching', 'ts_highlight']


def main():
    outdir = Path(sys.argv[1])
    paths = sys.argv[2:] or sorted(outdir.glob('*.json'))
    data = {'orig': {}, 'rs': {}}
    cold = {}
    for path in paths:
        payload = load(path)
        engine, file = payload['engine'], payload['file']
        if engine not in data or not (math.isfinite(payload['cold_ms']) and payload['cold_ms'] > 0):
            raise ValueError(f'invalid engine or first-call latency in {path}')
        if (engine, file) in cold:
            raise ValueError(f'duplicate results for {engine} {file}')
        measurements = index(payload, engine)
        if set(measurements) != {(file, op) for op in OPS}:
            raise ValueError(f'incomplete measurements for {engine} {file}')
        data[engine].update(measurements)
        cold[engine, file] = payload['cold_ms']

    if not cold or data['orig'].keys() != data['rs'].keys():
        raise ValueError('expected results for both engines on the same files')

    print("""## Tree-sitter benchmarks

Each file and engine gets a new headless Neovim process with offscreen
previews disabled. The first call includes parsing. The Rust plugin loads
the grammar from the runtime path and uses the tree-sitter crate with the
file size limit disabled. The benchmark checks that both engines found a
Tree-sitter delimiter before timing warm operations.""")
    for file in sorted({f for _, f in cold}):
        print(f'\n### {file}\n')
        print(f"The first call took {cold['orig', file]:,.1f} ms in vim-matchup "
              f"and {cold['rs', file]:,.1f} ms in Rust.\n")
        print('\n'.join(table(file, OPS, data['rs'], data['orig'])))


if __name__ == '__main__':
    sys.exit(main())
