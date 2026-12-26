#!/usr/bin/env bash
set -euo pipefail

if [[ "${1:-}" == --image ]]; then
    echo "${ImageOS:?}-${ImageVersion:?}"
    exit
fi

lists=(crates/aria-bench/corpus/librispeech-{small.txt,short.tsv,test-clean.tsv,long.tsv,pause.tsv})
if [[ "${1:-}" == --lists ]]; then
    shasum -a 256 "${lists[@]}" | shasum -a 256 | cut -d ' ' -f 1
    exit
fi

# The same inputs determine when to run and which baseline to reuse.
paths=(
    .cargo .github/workflows/accuracy.yml Cargo.lock Cargo.toml justfile rust-toolchain.toml
    crates/aria-bench/{scripts,corpus/dictation}
    "${lists[@]}"
    crates/aria-{bench,bench-driver,indexer,kit,primitives,settings,testkit}/{Cargo.toml,build.rs,src}

    crates/aria-{platform,stt,voice}/{Cargo.toml,build.rs}
    crates/aria-platform/src/{lib.rs,delivery/mod.rs,sqlite,sqlite.rs,volume,volume.rs}
    crates/aria-stt/src/{lib.rs,engine.rs,parakeet}
    crates/aria-voice/src/{lib.rs,config,dictation,hearing,history,history.rs,level.rs,speaker,stt}
)
git ls-tree -rz --full-tree "${1:?missing revision}" -- "${paths[@]}" | git hash-object --stdin
