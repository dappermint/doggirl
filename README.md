# doggirl

<img src="UI/Icons/macos/app_icon.iconset/icon_128x128.png" alt="doggirl paw logo" width="128" height="128">

doggirl is [dappermint](https://github.com/dappermint)'s hard fork of [ladybird](https://github.com/LadybirdBrowser/ladybird), an independent web browser built around its own standards-based engine. the fork focuses on browser performance and interaction latency. it keeps ladybird's [multi-process architecture](Documentation/ProcessArchitecture.md) and works on hot paths in the javascript engine, layout, style and rendering

v0.5.2 merges Ladybird through `fdc16b4cb86`, brings Doggirl’s shared JIT feedback and cross-realm templates to the updated compiler and refreshes Rust profile-guided optimisation using LibWeb tests. [release history](https://github.com/dappermint/doggirl/releases)

> [!IMPORTANT]
> doggirl is pre-alpha. expect compatibility gaps and crashes

## install on apple silicon

the prebuilt app requires macOS 14.4 or later. it is ad hoc signed and has not been notarised by Apple.

### Homebrew

install the latest release from [dappermint’s tap](https://github.com/dappermint/homebrew-tap)

```sh
brew tap dappermint/tap
brew trust --cask dappermint/tap/doggirl
brew install --cask dappermint/tap/doggirl
```

update with `brew upgrade --cask dappermint/tap/doggirl`.

### Nix

the nix flake installs a prebuilt macOS bundle on `aarch64-darwin` using a SHA-256 pin. try the release without installing it

```sh
nix run github:dappermint/doggirl/v0.5.2#doggirl
```

install the same release in your user profile

```sh
nix profile install github:dappermint/doggirl/v0.5.2#doggirl
doggirl
```

### add doggirl to your flake

pin the release in your `flake.nix` inputs

```nix
inputs.doggirl.url = "github:dappermint/doggirl/v0.5.2";
```

add `doggirl` to your `outputs` arguments. add the module and option below to your existing `nix-darwin` configuration's `modules` list

```nix
modules = [
  doggirl.darwinModules.default
  { programs.doggirl.enable = true; }
  # your other modules
];
```

apply your configuration with `sudo darwin-rebuild switch --flake .#my-mac`, using your configuration name in place of `my-mac`. the module installs the prebuilt bundle and exposes settings for profiles and launch flags. [nix module options](Documentation/Nix.md)

for a package list, use `doggirl.packages.aarch64-darwin.doggirl` in `environment.systemPackages` or `home.packages`

## v0.5.2 test results

- LibWeb passed 24,912 tests and skipped 121 on the profiled release build, with no failures, timeouts or crashes
- LibJS passed 10,710 runtime tests with 3 expected failures in each of four modes (default, interpreter, synchronous JIT and moving GC). all 1,114 JIT tests passed in both stress runs and all 221 IR tests passed
- all 170 LibGC C++ tests passed. the unpacked macOS bundle passed signature, HTTP, JavaScript, flex layout and canvas checks
- ten repository checks passed. workspace `cargo fmt --check` and strict Clippy still report existing issues from both branches

[full test results](https://github.com/dappermint/doggirl/releases/download/v0.5.2/test-results.json)

## v0.5.1 test results

- LibWeb passed 22,609 tests and skipped 121 on both the unprofiled merge and the fresh LibWeb-only PGO build, with zero failures, timeouts or crashes
- LibJS passed 9,717 runtime tests with 3 expected failures across normal, `LIBJS_JIT=off`, `LIBJS_JIT=sync` and `LIBGC_MOVE_EVERYTHING=1` runs, plus 849 JIT tests across `off`, `sync`, `stress-install`, `stress-exits=5` and moving GC
- LibGC passed all 149 C++ tests and 20 Rust unit tests, `libjs_jit` passed all 284 unit tests, and all 4 Rust static linters passed

[full test results](https://github.com/dappermint/doggirl/releases/download/v0.5.1/test-results.json)

## v0.5.0 test results

- LibWeb passed 20,954 tests and skipped 118. two tests failed with identical output on the baseline
- LibJS runtime passed 9,313 tests with three expected failures. all 101 AST and 171 bytecode files passed

[full test results](https://github.com/dappermint/doggirl/releases/download/v0.5.0/test-results.json)

## v0.4.3 test results

| check | result |
| --- | --- |
| libweb | 20,954 passed, 118 skipped, 1 failed, 1 timed out, 0 crashed (both intermittent timing cases passed 3/3 on solo rerun) |
| libjs runtime | 9,305 passed and 3 expected failures, with the same counts under moving gc |
| libjs ast, bytecode and jit | 101 ast and 171 bytecode files passed. all 810 jit stress tests and 102 ir tests passed |
| nix on apple silicon | 7 flake checks passed. the installed browser passed checks for http, javascript, flex layout, canvas and about-page audio |

[full test results](https://github.com/dappermint/doggirl/releases/download/v0.4.3/test-results.json)

## v0.4.2 test results

| check | result |
| --- | --- |
| libweb | 20,662 passed, 118 skipped, 0 failed, 0 crashed |
| libjs runtime | 9,294 passed and 3 expected failures, with the same counts under moving gc |
| libjs ast, bytecode and jit | 101 ast and 171 bytecode files passed. all 801 jit stress tests and 102 ir tests passed |
| nix on apple silicon | 7 flake checks passed. the installed browser passed checks for http, javascript, flex layout, canvas and about-page audio |

[full test results](https://github.com/dappermint/doggirl/releases/download/v0.4.2/test-results.json)

## v0.4.1 test results

| check | result |
| --- | --- |
| libweb | 20,662 passed, 0 failed, 0 crashed, 118 skipped |
| libjs runtime | 9,293 passed and 3 expected failures. the results matched with moving gc forced |
| libjs ast and bytecode | all 101 ast and 171 bytecode test files passed with moving gc forced |
| nix on apple silicon | all 7 flake checks passed. the packaged browser passed http, javascript, flex layout, canvas and about-page audio checks |

all 59 libweb cases that failed or crashed in v0.4.0 passed in v0.4.1. [test results](https://github.com/dappermint/doggirl/releases/download/v0.4.1/test-results.json)

## speedometer 3.1

### v0.5.2 development build against Firefox

on an Apple M5 Pro running macOS 27.4, the development build scored 50.86 against Firefox 162.0.2’s 48.63 (median scores across 12 paired, headless launches). the geometric mean of paired ratios put Doggirl 2.41% ahead, with a 95% confidence interval from +0.56% to +4.28%. an independent eight-pair repeat estimated +2.43%, with a wider interval from −0.57% to +5.52% that includes a tie.

we measured the engine before the release version bump. the profile used only LibWeb tests. the comparison combines upstream changes, Doggirl changes and profile-guided optimisation.

[raw runs and build hashes](https://github.com/dappermint/doggirl/releases/download/v0.5.2/speedometer-3.1.json)

### v0.5.1 fresh PGO against unprofiled merge, prior fresh PGO and chromium

| browser | median score | launch range |
| --- | ---: | ---: |
| doggirl v0.5.1 (fresh LibWeb PGO) | 37.53 | 34.91 to 39.12 |
| prior fresh-PGO control (`12c9bfa0450`) | 37.05 | 34.93 to 39.07 |
| doggirl v0.5.1 (no PGO) | 34.61 | 33.95 to 36.56 |
| chromium 160.0.8190.0 | 45.46 | 43.78 to 47.86 |

across 8 balanced blocks on an apple m5 pro running macOS 27.3, fresh LibWeb-only PGO lifted the merged build by +7.34% (95% confidence interval +5.45% to +9.26%, 8/8 blocks) with zero Speedometer training data. against the prior fresh-PGO control, v0.5.1 won 7 of 8 blocks (+1.18%, 95% confidence interval -1.53% to +3.97%, with one background CPU spike during block 4) and narrowed the gap to chromium from +22.58% to +21.15%

[raw runs and build hashes](https://github.com/dappermint/doggirl/releases/download/v0.5.1/speedometer-3.1.json)

### v0.4.3 against v0.4.2, upstream, chromium and firefox

| browser | median score | launch range |
| --- | ---: | ---: |
| doggirl v0.4.3 | 34.00 | 33.76 to 34.07 |
| doggirl v0.4.2 | 33.58 | 32.98 to 33.97 |
| upstream ladybird `690336455f` | 22.96 | 21.49 to 23.08 |
| chromium 160.0.8190.0 | 47.46 | 47.21 to 47.69 |
| firefox 161.0 | 51.91 | 51.58 to 52.55 |

across matched blocks, v0.4.3 scored +1.21% against v0.4.2 (95% confidence interval -0.22% to +2.66%) and +49.82% against upstream. it reached 71.6% of chromium's score (95% confidence interval 71.0% to 72.2%)

all five builds ran on the same apple m5 pro with macOS 27.3 on 3 december 2026. each build occupied each launch position once across five blocks. scored launches used fresh headless profiles, a 1280 × 900 css-pixel viewport at scale 1 and ten complete iterations. the harness excluded 1 failed block before retrying

[raw runs and build hashes](https://github.com/dappermint/doggirl/releases/download/v0.4.3/speedometer-3.1.json)

### v0.4.2 against v0.4.1, upstream, chromium and firefox

| browser | median score | launch range |
| --- | ---: | ---: |
| doggirl v0.4.2 | 34.06 | 33.98 to 34.10 |
| doggirl v0.4.1 | 34.06 | 33.81 to 34.19 |
| upstream ladybird `690336455f` | 23.09 | 22.83 to 23.24 |
| chromium 160.0.8190.0 | 47.93 | 47.68 to 48.10 |
| firefox 161.0 | 53.56 | 52.95 to 53.70 |

across matched blocks, v0.4.2 scored +0.02% against v0.4.1 (95% confidence interval -0.45% to +0.49%) and +47.45% against upstream. it reached 71.1% of chromium's score (95% confidence interval 70.7% to 71.4%)

all five builds ran on the same apple m5 pro with macOS 27.3 on 29 november 2026. each build occupied each launch position once across five blocks. scored launches used fresh headless profiles, a 1280 × 900 css-pixel viewport at scale 1 and ten complete iterations

[raw runs and build hashes](https://github.com/dappermint/doggirl/releases/download/v0.4.2/speedometer-3.1.json)

### v0.4.1 against v0.4.0 and upstream

v0.4.1 scored within run-to-run variation of v0.4.0 and led upstream ladybird in all six blocks

| browser | median score | launch range |
| --- | ---: | ---: |
| doggirl v0.4.1 | 32.45 | 31.68 to 33.07 |
| doggirl v0.4.0 | 32.18 | 31.47 to 33.41 |
| upstream ladybird [`690336455f`](https://github.com/LadybirdBrowser/ladybird/commit/690336455f478a3ee00403e2ef40b494550b8bc3) | 22.05 | 21.30 to 22.55 |

the paired score change was +0.2% (95% confidence interval -2.2% to +2.7%) against v0.4.0 and +47.2% (95% confidence interval +44.0% to +50.4%) against upstream

the published doggirl bundles and upstream ladybird ran on the same apple m5 pro with macOS 27.3 on 28 november 2026. each build ran three warm-up iterations in a separate launch. the six blocks covered all six launch orders. each scored launch ran headless with a fresh profile and a 1280 × 900 css-pixel viewport at device scale 1. all 20 workloads completed in every iteration. a launch score is the mean of its ten scored iterations. [benchmark](https://browserbench.org/Speedometer3.1/)

<details>
<summary>scores by block</summary>

| block | doggirl v0.4.1 | doggirl v0.4.0 | upstream ladybird |
| ---: | ---: | ---: | ---: |
| 1 | 31.68 | 31.50 | 22.08 |
| 2 | 32.86 | 32.35 | 22.55 |
| 3 | 32.60 | 33.41 | 22.27 |
| 4 | 31.78 | 31.47 | 21.78 |
| 5 | 32.29 | 33.14 | 21.30 |
| 6 | 33.07 | 32.02 | 22.01 |

</details>

### v0.4.0 against upstream, chromium and firefox

the v0.4.0 comparison ran on 28 november 2026 on an apple m5 pro running macOS 27.3. each browser ran headless with a fresh profile and a 1280 × 900 css-pixel viewport at scale 1. we ran eight blocks with one launch per browser in each block, counterbalanced the order, and scored ten full iterations per launch. the table shows the median and range of the eight launch scores. [benchmark](https://browserbench.org/Speedometer3.1/)

| browser | median score | launch range |
| --- | ---: | ---: |
| doggirl v0.4.0 | 33.95 | 32.03 to 34.33 |
| upstream ladybird [`690336455f`](https://github.com/LadybirdBrowser/ladybird/commit/690336455f478a3ee00403e2ef40b494550b8bc3) | 23.11 | 22.06 to 23.37 |
| chromium 160.0.8190.0, snapshot `1756980` | 47.64 | 45.78 to 48.11 |
| firefox 161.0 | 53.34 | 48.90 to 53.69 |

doggirl scored +46.2% versus upstream ladybird across matched blocks (95% interval +44.6% to +47.8%). these results apply to the builds and headless settings above. [raw runs and build hashes](https://github.com/dappermint/doggirl/releases/download/v0.4.0/speedometer-3.1.json)

## v0.4.2 typing and chart responsiveness

six alternating pairs per scenario measured trusted input to the first changed browser frame at 120 hz. both builds used the same instrumented hub to timestamp frames. the table gives the median launch p95 and the mean paired change with its 95% confidence interval

| interaction | v0.4.1 | v0.4.2 | paired change |
| --- | ---: | ---: | ---: |
| codemirror typing | 113.47 ms | 113.74 ms | +5.97 ms (-9.54 to +21.47) |
| perf dashboard drag | 16.79 ms | 17.37 ms | +0.20 ms (-1.16 to +1.56) |
| perf dashboard keyboard | 16.69 ms | 16.44 ms | +0.05 ms (-1.43 to +1.52) |

[raw interaction measurements](https://github.com/dappermint/doggirl/releases/download/v0.4.2/responsiveness.json)

## build and contribute

[build instructions](Documentation/BuildInstructionsLadybird.md) cover the source build. see the [fork's development guide](Documentation/DoggirlDevelopment.md) for its build and test workflow and [ladybird's documentation](Documentation/) for the engine. report fork-specific bugs in [doggirl issues](https://github.com/dappermint/doggirl/issues)

## licence

doggirl is distributed under the [two-clause bsd licence](LICENSE). the release includes source archives for bundled lgpl libraries
