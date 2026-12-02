#!/bin/bash
# Reproducible threading benchmark for LPPO.
#
# Usage: ./benches/threading_bench.sh [interp|native] [total_iters] [runs]
#
# Spawns W worker threads that each perform an equal share of a fixed total
# amount of CPU-bound work, so total work is identical across worker counts.
# Reports median wall time, tasks/sec, speedup and scaling efficiency
# relative to one worker.  Console output (the final sum) is separated from
# timing.
set -euo pipefail

ENGINE="${1:-interp}"
TOTAL="${2:-20000000}"
RUNS="${3:-5}"
LPPO="./target/debug/lppo"
TMPDIR="${TMPDIR:-/tmp}"
SRC="$TMPDIR/lppo_bench_src.lppo"

case "$ENGINE" in
  interp) RUN_MODE="run" ;;
  native) RUN_MODE="build" ;;
  *) echo "unknown engine: $ENGINE (use interp or native)"; exit 2 ;;
esac

now_ms() { date +%s.%N; }

gen_src() {
  local W="$1" TOTAL="$2"
  local chunk=$(( TOTAL / W ))
  {
    echo "proc worker(start: Int64, lim: Int64) -> Int64 {"
    echo "    let mut acc: Int64 = 0;"
    echo "    let mut i: Int64 = start;"
    echo "    while i < lim {"
    echo "        acc = acc + i;"
    echo "        i = i + 1;"
    echo "    }"
    echo "    return acc;"
    echo "}"
    echo "proc main() -> Void {"
    local w
    for ((w=0; w<W; w++)); do
      local s=$(( w * chunk ))
      local e=$(( (w + 1) * chunk ))
      [ "$w" -eq $(( W - 1 )) ] && e=$TOTAL
      echo "    let own h$w: JoinHandle = spawn { worker($s, $e) };"
    done
    for ((w=0; w<W; w++)); do
      echo "    let own r$w: Int64 = await h$w;"
    done
    echo "    let mut s: Int64 = r0;"
    for ((w=1; w<W; w++)); do
      echo "    s = s + r$w;"
    done
    echo "    out s;"
    echo "}"
  } > "$SRC"
}

# Compute sum of numbers read from stdin.
sum_col() { awk '{s+=$1} END{printf "%.10f", s}'; }
# Median of numbers read from stdin.
median_col() {
  awk '{a[NR]=$1} END{
    n=NR; for(i=1;i<=n;i++) for(j=i+1;j<=n;j++) if(a[i]>a[j]){t=a[i];a[i]=a[j];a[j]=t}
    if(n%2==1) printf "%.10f", a[(n+1)/2];
    else printf "%.10f", (a[n/2]+a[n/2+1])/2;
  }'
}
# awk expression evaluator: calc "expr" with vars.
calc() { awk -v v1="${1:-}" -v v2="${2:-}" -v v3="${3:-}" -v v4="${4:-}" "BEGIN{printf \"%.6f\", $5}"; }

run_once() {
  local out bin="$TMPDIR/lppo_bench_native"
  if [ "$RUN_MODE" = "native" ]; then
    out="$("$LPPO" build "$SRC" -o "$bin" -O 2 --release 2>&1)" || { echo "build failed: $out" >&2; return 1; }
    out="$("$bin" 2>&1)" || { echo "run failed: $out" >&2; return 1; }
  else
    out="$("$LPPO" run "$SRC" 2>&1)" || { echo "run failed: $out" >&2; return 1; }
  fi
  echo "$out" | grep -E '^-?[0-9]+$' | tail -1
}

echo "LPPO threading benchmark"
echo "  engine        : $ENGINE"
echo "  total iters   : $TOTAL"
echo "  runs/config   : $RUNS"
echo "  workers       : 1 2 4 8 10 16"
echo

base=""
for W in 1 2 4 8 10 16; do
  gen_src "$W" "$TOTAL"
  times=""
  sum=""
  for ((r=0; r<RUNS; r++)); do
    t0=$(now_ms)
    sum=$(run_once)
    t1=$(now_ms)
    dt=$(echo "$t1 $t0" | awk '{printf "%.6f", $1-$2}')
    times="$times
$dt"
  done
  med=$(echo "$times" | median_col)
  if [ -z "$base" ]; then base="$med"; fi
  speedup=$(echo "$base $med" | awk '{printf "%.3f", $1/$2}')
  eff=$(echo "$speedup $W" | awk '{printf "%.3f", $1/$2}')
  tsec=$(echo "$TOTAL $med" | awk '{printf "%.3f", $1/$2}')
  printf "  W=%2d  median=%.4fs  tasks/sec=%s  speedup=%s  efficiency=%s  sum=%s\n" \
    "$W" "$med" "$tsec" "$speedup" "$eff" "$sum"
done

echo
echo "Note: wall time includes startup and thread creation; the parallel loop is"
echo "      the computation, separated from the single 'out' of the final sum."
