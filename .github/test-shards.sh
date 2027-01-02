#!/usr/bin/env bash
# Shards of the `test` and `test-macos` jobs in `.github/workflows/ci.yml`, one job per OS and shard.
#
#   test-shards.sh matrix        JSON list of shard names; fails unless check passes
#   test-shards.sh check         checks that each default member is in exactly one shard, and lists them
#   test-shards.sh run SHARD [ARG...]  runs `cargo test` on SHARD's packages (set PROPTEST_CASES); a kvik part
#                                passes ARGs (e.g. `--features jiff`) to each of its cargo runs
#
# Each table line is: shard name, then crate directories of default members. A shard
# runs every target of its packages (unit, integration and doc tests), so a package in
# exactly one shard runs each of its tests exactly once. The filter `--rest` selects every
# default member no other shard names, so a new crate always runs somewhere.
#
# A package written `dir#part` is split by test target across shards; `kvik#a` to `kvik#f`
# together run every target of kvik once (see `run_kvik`). Part c takes the library tests the
# other parts skip, part d the library's durable::tree tests, part f the consumer crash differential
# and the stray copies property, and part e every integration target a, b and f do not name and the doc tests.
#
# Linux test time at 1,024 cases: kvik lib durable::read 740 s, durable::compact 570 s,
# durable::tree 450 s, the rest of the lib small; kvik integration targets 650 s in all, of
# which saved_points 185 s and gates_durable 112 s. Windows ran about 1.8 times slower and
# macOS about 2.3. Here at 1,024 cases (train 18): part c's library tests 590 s, durable::tree
# 490 s, part e 450 s with its build, each led by one long property; part f 460 s on four test
# threads (Q-12807). Rebalance when a shard's job nears 20 minutes. The matrix keeps the table's order, and macOS starts two shards at a time
# in that order, so the longest there (kvik-e, 64 minutes) is first.
set -euo pipefail

SHARDS='
kvik-e  kvik#e
kvik-a  kvik#a
kvik-b  kvik#b
kvik-c  kvik#c
kvik-d  kvik#d
kvik-f  kvik#f
log     log
model   model --rest
'

cd "$(dirname "$0")/.."

rows() { grep -v '^[[:space:]]*$' <<<"$SHARDS"; }

# The default members' crate directories, from the workspace manifest.
PART_A_TESTS="gates_durable"
PART_B_TESTS="saved_points"
PART_F_TESTS="consumer_crash_differential stray_copies_property"

members() { sed -n 's/^default-members = \[\(.*\)\]$/\1/p' Cargo.toml | tr -d '" ' | tr ',' '\n' | grep .; }

named() { rows | awk '{ for (i = 2; i <= NF; i++) if ($i != "--rest") { sub(/#.*/, "", $i); print $i } }' | sort -u; }

# The crate directories of a shard.
crates_of() {
    local c
    rows | awk -v s="${1:-}" '$1 == s { found = 1 } END { exit !found }' ||
        { echo "unknown shard: ${1:-}" >&2; exit 2; }
    for c in $(rows | awk -v s="$1" '$1 == s { for (i = 2; i <= NF; i++) print $i }'); do
        if [[ $c == --rest ]]; then
            comm -23 <(members | sort) <(named | sort)
        else
            echo "$c"
        fi
    done
}

# Integration targets of kvik that parts a, b and f do not name.
rest_tests() {
    local t
    for t in kvik/tests/*.rs kvik/tests/*/main.rs; do
        t=${t#kvik/tests/}; t=${t%.rs}; t=${t%/main}
        [[ " $PART_A_TESTS $PART_B_TESTS $PART_F_TESTS " == *" $t "* ]] || echo "$t"
    done
}

# Runs every test binary whatever one before it gives, and fails if any did.
tests() { cargo test --locked --no-fail-fast "$@"; }

run_kvik() {
    local t red=0 part=$1 args=(-p kvik)
    shift
    args+=("$@")
    case $part in
    a)
        tests "${args[@]}" --lib -- durable::read:: || red=1
        for t in $PART_A_TESTS; do args+=(--test "$t"); done
        tests "${args[@]}" || red=1
        ;;
    b)
        tests "${args[@]}" --lib -- durable::compact:: || red=1
        for t in $PART_B_TESTS; do args+=(--test "$t"); done
        tests "${args[@]}" || red=1
        ;;
    c)
        tests "${args[@]}" --lib -- --skip durable::read:: --skip durable::compact:: \
            --skip durable::tree:: || red=1
        ;;
    d)
        tests "${args[@]}" --lib -- durable::tree:: || red=1
        ;;
    e)
        tests "${args[@]}" --doc || red=1
        for t in $(rest_tests); do args+=(--test "$t"); done
        tests "${args[@]}" || red=1
        ;;
    f)
        for t in $PART_F_TESTS; do args+=(--test "$t"); done
        tests "${args[@]}" || red=1
        ;;
    *) echo "unknown kvik part: $part" >&2; exit 2 ;;
    esac
    return "$red"
}

package_of() { sed -n 's/^name = "\(.*\)"$/\1/p' "$1/Cargo.toml" | head -n 1; }

check() {
    local all selected missing twice extra
    all=$(members | sort)
    [[ -n $all ]] || { echo "no default members in Cargo.toml" >&2; exit 1; }
    selected=
    for name in $(rows | awk '{ print $1 }'); do
        one=$(crates_of "$name")
        echo "$name: $(tr '\n' ' ' <<<"$one")" >&2
        selected+="$one"$'\n'
    done
    selected=$(grep . <<<"$selected" | sort)
    twice=$(uniq -d <<<"$selected")
    parts=$(grep '#' <<<"$selected" | tr '\n' ' ')
    [[ $parts == *"kvik#a kvik#b kvik#c kvik#d kvik#e kvik#f "* || -z $parts ]] || twice+=$'\n'"split package parts: $parts"
    selected=$(sed 's/#.*//' <<<"$selected" | sort -u)
    missing=$(comm -23 <(echo "$all") <(echo "$selected"))
    extra=$(comm -13 <(echo "$all") <(echo "$selected"))
    [[ -z $missing ]] || printf 'In no shard:\n%s\n' "$missing" >&2
    [[ -z $extra ]] || printf 'Not a default member:\n%s\n' "$extra" >&2
    [[ -z $twice ]] || printf 'In more than one shard:\n%s\n' "$twice" >&2
    [[ -z $missing && -z $extra && -z $twice ]] || exit 1
    echo "all $(grep -c . <<<"$all") default members, each in exactly one shard" >&2
}

case "${1:-}" in
matrix)
    check
    rows | awk 'BEGIN { printf "[" } { printf "%s\"%s\"", (NR > 1 ? "," : ""), $1 } END { print "]" }'
    ;;
check) check ;;
run)
    crates=$(crates_of "${2:-}")
    [[ -n $crates ]] || { echo "shard ${2:-} has no packages" >&2; exit 1; }
    args=()
    if [[ $crates == kvik#* ]]; then run_kvik "${crates#kvik#}" "${@:3}"; exit; fi
    for c in $crates; do args+=(-p "$(package_of "$c")"); done
    tests "${args[@]}"
    ;;
*)
    sed -n '4,7s/^#  *//p' "$0" >&2
    exit 2
    ;;
esac
