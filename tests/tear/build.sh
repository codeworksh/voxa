#!/bin/bash
set -eu
cd "$(dirname "$0")"
(cd ../.. && PATH="$PWD/.tools/cmake/data/bin:$PATH" cargo build --locked)
build_bridge() {
  clang -dynamiclib -fobjc-arc -fblocks "$1.m" -framework ScreenCaptureKit \
    -framework CoreMedia -framework CoreAudio -framework ServiceManagement \
    -framework Cocoa -framework Carbon -framework AVFoundation -framework AudioToolbox \
    -framework ApplicationServices -o "../../target/$2.dylib"
}
build_bridge bridge tear
rustc --edition 2024 --crate-type cdylib spoken.rs -o ../../target/tear-spoken.dylib
for harness in lifecycle settings activity vocab; do
  build_bridge "$harness" "tear-$harness"
done

# Use the freshly built executable with the same local model as tests/tagger.sh.
if [ -d ../../target/debug/Voxa.app/Contents/Resources/cleanup-v3 ]; then
  mkdir -p ../../target/tear-tagger/MacOS
  cp ../../target/debug/voxa ../../target/tear-tagger/MacOS/voxa
  ln -sfn ../debug/Voxa.app/Contents/Resources ../../target/tear-tagger/Resources
fi

# A real path for option validation. No recording or speech model is required.
mkdir -p ../../target/tear-inputs
touch ../../target/tear-inputs/empty.wav
