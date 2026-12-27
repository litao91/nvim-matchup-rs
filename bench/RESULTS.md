# Classic matching benchmarks

Run `make bench` after generating the fixtures with `python3 bench/gen.py`.
Each engine runs in a separate headless Neovim process with the same buffers.
Both processes disable Tree-sitter, syntax highlighting and offscreen previews.
The driver checks the active engine on each fixture and verifies the number of
delimiters returned by every raw lookup. Both engines must agree on that count.

## Environment

- Neovim 0.14.0-dev+g2e57153ec4 with `--clean -u NONE`
- Intel(R) Xeon(R) CPU E5-2682 v4 @ 2.50GHz
- Linux 3.10.0-327.ali2017.alios7.x86_64
- Rust release build with LTO and one code generation unit
- Reference engine from vim-matchup `0106b1a`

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

## nested_c_10k.c

| Operation | Delimiters | vim-matchup median (ms) | Rust median (ms) | Speedup | vim-matchup p95 (ms) | Rust p95 (ms) |
|---|---:|---:|---:|---:|---:|---:|
| matching_outer | 1 | 14.1918 | 0.0362 | 391.8× | 14.7140 | 0.0563 |
| matching_middle | 2 | 4.0261 | 0.0096 | 419.4× | 4.1766 | 0.0253 |
| surrounding_deep | 0 | 531.3651 | 0.0133 | 39,820.5× | 533.1335 | 0.0264 |
| highlight | — | 0.5691 | 0.0153 | 37.2× | 2.8114 | 0.0374 |
| motion_unmatched | — | 551.7827 | 0.0243 | 22,688.4× | 554.6767 | 0.0449 |

## nested_c_2k.c

| Operation | Delimiters | vim-matchup median (ms) | Rust median (ms) | Speedup | vim-matchup p95 (ms) | Rust p95 (ms) |
|---|---:|---:|---:|---:|---:|---:|
| matching_outer | 1 | 7.4400 | 0.0362 | 205.5× | 7.5839 | 0.0469 |
| matching_middle | 2 | 2.2064 | 0.0098 | 224.6× | 2.2998 | 0.0132 |
| surrounding_deep | 0 | 111.0172 | 0.0133 | 8,339.6× | 111.6369 | 0.0210 |
| highlight | — | 0.5732 | 0.0154 | 37.2× | 2.7903 | 0.0268 |
| motion_unmatched | — | 115.2446 | 0.0241 | 4,782.7× | 115.6918 | 0.0324 |

## nested_c_50k.c

| Operation | Delimiters | vim-matchup median (ms) | Rust median (ms) | Speedup | vim-matchup p95 (ms) | Rust p95 (ms) |
|---|---:|---:|---:|---:|---:|---:|
| matching_outer | 1 | 7.3295 | 0.0370 | 198.3× | 7.3634 | 0.0431 |
| matching_middle | 2 | 2.1996 | 0.0102 | 216.2× | 2.2674 | 0.0189 |
| surrounding_deep | 0 | 2,615.7006 | 0.0141 | 185,774.2× | 2,643.5033 | 0.0207 |
| highlight | — | 0.5410 | 0.0155 | 34.9× | 2.7690 | 0.0355 |
| motion_unmatched | — | 758.4676 | 0.0248 | 30,622.9× | 758.6821 | 0.0263 |

## nested_lua_10k.lua

| Operation | Delimiters | vim-matchup median (ms) | Rust median (ms) | Speedup | vim-matchup p95 (ms) | Rust p95 (ms) |
|---|---:|---:|---:|---:|---:|---:|
| matching_outer | 1 | 10.1418 | 0.1219 | 83.2× | 10.3970 | 0.1327 |
| matching_middle | 2 | 2.7000 | 0.0158 | 171.3× | 2.8617 | 0.0205 |
| surrounding_deep | 0 | 571.3840 | 0.0087 | 65,767.0× | 573.8176 | 0.0185 |
| highlight | — | 0.5762 | 0.0148 | 39.0× | 3.2768 | 0.0314 |
| motion_unmatched | — | 597.0044 | 0.0146 | 41,003.1× | 600.4769 | 0.0184 |

## nested_lua_2k.lua

| Operation | Delimiters | vim-matchup median (ms) | Rust median (ms) | Speedup | vim-matchup p95 (ms) | Rust p95 (ms) |
|---|---:|---:|---:|---:|---:|---:|
| matching_outer | 1 | 10.1261 | 0.1220 | 83.0× | 10.2843 | 0.1502 |
| matching_middle | 2 | 2.6699 | 0.0159 | 168.2× | 2.7608 | 0.0233 |
| surrounding_deep | 0 | 120.6795 | 0.0087 | 13,864.8× | 121.2004 | 0.0095 |
| highlight | — | 0.5674 | 0.0132 | 43.0× | 3.2666 | 0.0272 |
| motion_unmatched | — | 126.7442 | 0.0146 | 8,657.4× | 127.2242 | 0.0155 |

## nested_lua_50k.lua

| Operation | Delimiters | vim-matchup median (ms) | Rust median (ms) | Speedup | vim-matchup p95 (ms) | Rust p95 (ms) |
|---|---:|---:|---:|---:|---:|---:|
| matching_outer | 1 | 10.2148 | 0.1232 | 82.9× | 10.3786 | 0.1319 |
| matching_middle | 2 | 2.7134 | 0.0168 | 161.5× | 2.7470 | 0.0201 |
| surrounding_deep | 0 | 2,841.7757 | 0.0093 | 306,754.7× | 2,845.1432 | 0.0169 |
| highlight | — | 0.5493 | 0.0135 | 40.6× | 3.4386 | 0.0476 |
| motion_unmatched | — | 755.8095 | 0.0147 | 51,290.0× | 756.5014 | 0.0168 |

## nested_vim_10k.vim

| Operation | Delimiters | vim-matchup median (ms) | Rust median (ms) | Speedup | vim-matchup p95 (ms) | Rust p95 (ms) |
|---|---:|---:|---:|---:|---:|---:|
| matching_outer | 1 | 10.6649 | 0.1041 | 102.5× | 11.0961 | 0.1198 |
| matching_middle | 2 | 3.7356 | 0.0186 | 200.7× | 4.0062 | 0.0265 |
| surrounding_deep | 0 | 758.5076 | 0.0096 | 79,011.2× | 808.5564 | 0.0175 |
| highlight | — | 0.7457 | 0.0185 | 40.4× | 4.4053 | 0.0351 |
| motion_unmatched | — | 755.0696 | 0.0156 | 48,352.3× | 755.8277 | 0.0159 |

## nested_vim_2k.vim

| Operation | Delimiters | vim-matchup median (ms) | Rust median (ms) | Speedup | vim-matchup p95 (ms) | Rust p95 (ms) |
|---|---:|---:|---:|---:|---:|---:|
| matching_outer | 1 | 10.6747 | 0.1043 | 102.4× | 10.9377 | 0.1132 |
| matching_middle | 2 | 3.7438 | 0.0180 | 208.5× | 3.8953 | 0.0225 |
| surrounding_deep | 0 | 166.9227 | 0.0096 | 17,475.2× | 167.7072 | 0.0106 |
| highlight | — | 0.7514 | 0.0178 | 42.3× | 4.4388 | 0.0285 |
| motion_unmatched | — | 175.9137 | 0.0155 | 11,346.3× | 176.7657 | 0.0161 |

## nested_vim_50k.vim

| Operation | Delimiters | vim-matchup median (ms) | Rust median (ms) | Speedup | vim-matchup p95 (ms) | Rust p95 (ms) |
|---|---:|---:|---:|---:|---:|---:|
| matching_outer | 1 | 10.6356 | 0.1100 | 96.7× | 11.7648 | 0.1138 |
| matching_middle | 2 | 3.8000 | 0.0211 | 180.2× | 3.9569 | 0.0296 |
| surrounding_deep | 0 | 3,784.1069 | 0.0096 | 392,868.2× | 3,803.1454 | 0.0196 |
| highlight | — | 0.7502 | 0.0187 | 40.2× | 4.4620 | 0.0564 |
| motion_unmatched | — | 754.8929 | 0.0153 | 49,300.7× | 755.3188 | 0.0172 |

## real_vim_50k.vim

| Operation | Delimiters | vim-matchup median (ms) | Rust median (ms) | Speedup | vim-matchup p95 (ms) | Rust p95 (ms) |
|---|---:|---:|---:|---:|---:|---:|
| matching_outer | 2 | 2.4095 | 0.0185 | 130.4× | 2.4226 | 0.0218 |
| matching_middle | 2 | 2.5509 | 0.0125 | 204.4× | 2.5620 | 0.0164 |
| surrounding_deep | 0 | 12,693.2300 | 0.0936 | 135,588.3× | 12,697.3973 | 0.1273 |
| highlight | — | 1.0546 | 0.0154 | 68.4× | 3.1013 | 0.0502 |
| motion_unmatched | — | 751.8877 | 0.1596 | 4,710.6× | 783.4227 | 0.1627 |

## Geometric mean of median ratios across files

| Operation | Speedup |
|---|---:|
| matching_outer | 128.3× |
| matching_middle | 207.2× |
| surrounding_deep | 64,618.0× |
| highlight | 41.6× |
| motion_unmatched | 19,440.0× |
