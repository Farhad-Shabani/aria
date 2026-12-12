#!/usr/bin/env bash
set -euo pipefail

lists=(crates/aria-bench/corpus/librispeech-{pr.txt,short.tsv,test-clean.tsv})
if [[ "${1:-}" == --lists ]]; then
    shasum -a 256 "${lists[@]}" | shasum -a 256 | cut -d ' ' -f 1
    exit
fi

# The same inputs decide whether to run and which main results we can reuse.
paths=(
    .cargo .github/workflows/accuracy.yml Cargo.lock Cargo.toml justfile rust-toolchain.toml
    crates/aria-{bench,bench-driver,indexer,kit,platform,primitives,settings,stt,testkit,voice}/{Cargo.toml,build.rs}
    crates/aria-bench/{scripts,corpus/dictation}
    "${lists[@]}"
    crates/aria-bench/src/{lib.rs,fetch.rs,interrupt.rs,librispeech.rs,speech,word_errors}
    crates/aria-bench/src/bin/aria-bench/{main,flag_path,stt}.rs
    crates/aria-{bench-driver,indexer,primitives,settings}/src
    crates/aria-kit/src/{lib.rs,audio,backend,segmentation,speaker,transcription,voice_activity}
    crates/aria-platform/src/{lib.rs,delivery/mod.rs,sqlite,sqlite.rs,volume,volume.rs}
    crates/aria-stt/src/{lib.rs,engine.rs,parakeet}
    crates/aria-testkit/src/{lib,artifact,stats}.rs
    crates/aria-voice/src/{lib.rs,config,dictation,hearing,level.rs,speaker,stt}
)
git ls-tree -rz --full-tree "${1:?missing revision}" -- "${paths[@]}" | git hash-object --stdin
