#!/usr/bin/env bash
# Keeps comments in `.rs` files to the rule in CONTRIBUTING.md. Counts, for each crate:
#
#   blocks   plain `//` comment blocks of 6 lines or more (rustdoc is not counted)
#   private  comment lines that cite a design document not in this repository, such as "design section 6"
#   unknown  distinct Q numbers found in neither model/OPEN-QUESTIONS.md nor docs/
#
#   scripts/comment-check.sh          fails when a count is above its line in scripts/comment-allow.txt
#   scripts/comment-check.sh counts   prints the counts in that file's format
#   scripts/comment-check.sh list     prints every hit
#
# The allow list only shrinks: lower a line when its crate improves, never raise one.
set -euo pipefail
export LC_ALL=C
cd "$(dirname "$0")/.."

allow=scripts/comment-allow.txt
design='design('\''s)? (§|[Ss]ections? |[Aa]mendment |[A-Z]{0,2}-?[0-9])'
design+='|design [a-z]+(-[a-z]+)+ (§|section |[A-Z]?[0-9])'
design+='|(query|track|cuts|compaction|restore|repair|backup) design([^a-z.]|$)'
design+='|[a-z]+-[0-9][0-9][a-z]?( design)? (§|section |[A-Z]{0,2}\.?[0-9])'
design+='|(^|[^A-Za-z0-9_.-])A[0-9]+\.[0-9]'

rust() { git grep --untracked "$@" -- '*.rs'; }

# Each line's leading path, cut to its crate: `spikes/x` and `tools/x` are crates, a fuzz workspace is its parent's.
crates() { sed -E 's#^((spikes|tools)/[^/]+|[^/:]+)[/:].*#\1#'; }

blocks() {
    rust -lE '^[[:space:]]*//' | tr '\n' '\0' | xargs -0 awk '
        function flush() { if (n >= 6) print file ":" start ": block of " n " lines"; n = 0 }
        FNR == 1 { flush(); file = FILENAME }
        /^[[:space:]]*\/\/([^\/!]|$)/ { if (!n) start = FNR; n++; next }
        { flush() }
        END { flush() }'
}

private() { rust -nE "//.*($design)" || true; }

# A crate and a number a line, each pair once.
unknown() {
    local known
    known=$(grep -rhoE 'Q-[0-9]+' model/OPEN-QUESTIONS.md docs | sort -u)
    rust -oE 'Q-[0-9]+' | sed -E 's#^((spikes|tools)/[^/]+|[^/:]+)[/:].*:(Q-[0-9]+)$#\1 \3#' | sort -u |
        awk 'NR == FNR { known[$1]; next } !($2 in known)' <(echo "$known") -
}

counts() {
    { rust -l '' | crates | sort -u | sed 's/$/ crate/'
      blocks | crates | sed 's/$/ blocks/'
      private | crates | sed 's/$/ private/'
      unknown | sed 's/ .*/ unknown/'; } |
        awk '{ n[$1, $2]++; if ($2 == "crate") c[$1] }
            END { for (k in c) print k, n[k, "blocks"] + 0, n[k, "private"] + 0, n[k, "unknown"] + 0 }' | sort
}

case "${1:-check}" in
counts) counts ;;
list) blocks; private; unknown ;;
check)
    now=$(counts)
    # A crate with no line is allowed nothing.
    awk '
        BEGIN { split("blocks private unknown", kind) }
        /^#/ || !NF { next }
        NR == FNR { for (i = 1; i <= 3; i++) allowed[$1, i] = $(i + 1); next }
        { for (i = 1; i <= 3; i++) {
            a = allowed[$1, i] + 0; c = $(i + 1)
            if (c > a) { printf "%s: %s is %d, above the %d allowed\n", $1, kind[i], c, a; bad = 1 }
            if (c < a) printf "%s: %s is %d, below the %d allowed: lower its line\n", $1, kind[i], c, a
        } }
        END { exit bad }' "$allow" <(echo "$now") >&2 || {
        echo "see the comment rule in CONTRIBUTING.md; 'scripts/comment-check.sh list' prints every hit" >&2
        exit 1
    }
    ;;
*) echo "usage: $0 [check|counts|list]" >&2; exit 2 ;;
esac
