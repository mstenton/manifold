#!/bin/bash
# Clean-build each candidate alone (release, Manifold's profile = default release) and
# report wall time and binary size above the baseline. Own target dir per run is wiped.
cd "$(dirname "$0")"
export CARGO_TARGET_DIR=$PWD/target
for feat in "" mime_guess xdg-mime tree_magic_mini infer file-format magic lofty imagesize kamadak-exif image freedesktop-icons freedesktop-desktop-entry md-5 procfs; do
  rm -rf target
  cargo fetch -q 2>/dev/null
  s=$(date +%s.%N)
  cargo build --release -q --offline ${feat:+--features $feat} 2>&1 | grep -E "^error" -A5
  e=$(date +%s.%N)
  bin=target/release/size
  sz=$(stat -c%s $bin); cp $bin /tmp/claude-1000/s/915108524858/scratchpad/size.strip; strip /tmp/claude-1000/s/915108524858/scratchpad/size.strip; st=$(stat -c%s /tmp/claude-1000/s/915108524858/scratchpad/size.strip)
  deps=$(cargo tree --offline -e normal --prefix none ${feat:+--features $feat} 2>/dev/null | sort -u | wc -l)
  python3 -c "import sys;print('%-28s build %6.1f s  binary %9d  stripped %9d  crates %3d' % (sys.argv[1], float(sys.argv[2])-float(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5]), int(sys.argv[6])))" "${feat:-BASELINE}" $e $s $sz $st $deps
done
rm -rf target
