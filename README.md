# wasm_compile_check

Checks whether a change to the IC's Wasm config / limits breaks the validation or
compilation of canister modules installed on mainnet.

## Setup

Needs a clone of the `ic` repo next to this directory:

```
some_dir/
├── ic/
└── wasm_compile_check/
```

`Cargo.lock` was seeded from `ic` commit `1c1731ae61f4709ad364622afb882a6b27181148`.
When the IC dependencies change, copy its `Cargo.lock` over here and rebuild. 

Needs an ssh key with admin access to the DFINITY mainnet nodes in the ssh agent.

## Test a change

Edit the code in `../ic`, rebuild, run `check --fresh`, look at `failures.tsv`.

## Build

```
cargo build --release
```

## Run

From this directory, in this order:

```
./target/release/wasm_compile_check nodes
./target/release/wasm_compile_check hashes
./target/release/wasm_compile_check download
./target/release/wasm_compile_check check --fresh
```

1. `nodes`: finds one DFINITY node per subnet → `nodes.tsv`
2. `hashes`: collects all unique module hashes → `hashes.tsv`
3. `download`: downloads the modules → `modules/`
4. `check`: validates and compiles them → `failures.tsv`, `timings.tsv`

`hashes` and `download` ask for one touch of the hardware token per node.

For a partial run, download only chunk K of M: `download --chunk 1/100`.

`check` without `--fresh` resumes an interrupted run.

## More

`./target/release/wasm_compile_check <subcommand> --help` lists the files each
subcommand reads and writes.
