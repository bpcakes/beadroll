#!/bin/sh
# Usage: fuzz/seed.sh OUT [EXPORT...] — OUT must be outside this checkout.
set -eu

if [ $# -lt 1 ]; then
    echo "usage: fuzz/seed.sh OUT [EXPORT...]" >&2
    exit 2
fi
repo=$(cd "$(dirname "$0")/.." && pwd -P)
refuse() {
    echo "fuzz/seed.sh: $1" >&2
    exit 2
}
case $1 in
    /*) path=$1 ;;
    *) path=$(pwd -P)/$1 ;;
esac
shift
rest=
while [ ! -d "$path" ]; do
    name=$(basename "$path")
    case $name in
        . | ..) refuse "give OUT without . or .. among the directories it would make" ;;
    esac
    rest=/$name$rest
    path=$(dirname "$path")
done
out=$(cd "$path" && pwd -P)$rest
case "$out/" in
    "$repo"/*) refuse "$out is inside the checkout $repo; give a directory outside it" ;;
esac
bead=${BEAD:-$repo/target/debug/bead}
[ -x "$bead" ] || refuse "no bead at $bead: run cargo build --package beadroll, or set BEAD"
mkdir -p "$out/segment" "$out/import" "$out/board_segment" "$out/artifacts"

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
mkdir -p "$scratch/home"
printf '[user]\n\tname = seed\n\temail = seed@example.invalid\n[init]\n\tdefaultBranch = main\n' \
    > "$scratch/home/.gitconfig"
git_() {
    env -i PATH="$PATH" HOME="$scratch/home" git "$@"
}
on() {
    m=$1
    shift
    (cd "$scratch/$m" && env -i PATH="$PATH" HOME="$scratch/home" BEAD_HOME="$scratch/store-$m" \
        "$bead" "$@")
}
bead() {
    on "$@" > /dev/null
}
key() {
    on "$@" --json | sed -n 's/^{"id": "\([^"]*\)".*/\1/p'
}
remote() {
    origin=$scratch/$1.git
    shift
    git_ init -q --bare "$origin"
    for m in "$@"; do
        git_ clone -q "$origin" "$scratch/$m" 2> /dev/null
    done
    git_ -C "$scratch/$1" commit -q --allow-empty -m seed
    git_ -C "$scratch/$1" push -q origin main
}

remote alone a
bead a init --prefix fz --import "$repo/infra/seed.jsonl"
one=$(key a create 'Quotes " and \ backslashes' -d "$(printf 'tab\there\nnew line, \342\200\250 and \360\237\230\200')")
two=$(key a create 'Ünïcödé — ✓ 中文 עברית' -p 0 -t bug -l alpha -l 'β' --parent "$one")
three=$(key a create 'Loose end' --acceptance "$(printf 'all \001 controls \037 and DEL \177')")
bead a comments add "$one" "$(printf 'a comment\nover two lines \033[1m with an escape')"
bead a dep add "$two" "$three"
bead a update "$one" --notes 'notes: {"json": [1, 2.5, -0.0, 1e300]}' --add-label urgent
bead a claim "$one"
bead a release "$one"
bead a claim "$two"
bead a close "$two" -r 'done, "quoted"'
bead a reopen "$two"
bead a delete "$three" -r 'not needed'
bead a sync
bead a export -o "$scratch/export.jsonl"

remote duo b c d
bead b init --prefix du
x=$(key b create 'Shared' -d 'both edit this')
y=$(key b create 'Second' -l one)
bead c init
bead b update "$x" --title 'b says' --offline
bead c update "$x" --title 'c says' --offline
bead b update "$y" --add-label two --offline
bead c update "$y" --remove-label one --offline
bead b claim "$y" --offline
bead c claim "$y" --offline
bead b dep add "$y" "$x" --offline
bead c comments add "$x" 'from c' --offline
cp -R "$scratch/store-c" "$scratch/store-d"
bead d comments add "$x" 'from a copy of c' --offline
bead d update "$y" --priority 0 --offline
bead c close "$x" -r 'c is done' --offline
bead b sync
bead c sync
if refused=$(on d sync 2>&1 > /dev/null); then
    refuse "a copy of c's store synced as c"
fi
case $refused in
    *"the same machine identity is being used from two places"*) ;;
    *) refuse "the copy's sync failed otherwise: $refused" ;;
esac
bead b sync
z=$(key b create 'After the merge' --parent "$x")
bead c sync
bead c update "$z" --status blocked

cut_into() {
    if [ "$(wc -l < "$1")" -le "$4" ]; then
        cp "$1" "$2/$3"
    else
        split -l "$4" -a 4 "$1" "$2/$3-"
    fi
}
stores="$scratch/store-a $scratch/store-b $scratch/store-c $scratch/store-d"
n=0
# shellcheck disable=SC2086
for file in $(find $stores -type f -name '*.jsonl' | sort); do
    n=$((n + 1))
    cut_into "$file" "$out/segment" "segment-$n" 16
done
# shellcheck disable=SC2086
for file in $(find $stores -type f -name '*.json' | sort); do
    n=$((n + 1))
    cp "$file" "$out/segment/file-$n"
done
journals=$(find "$scratch/store-b" "$scratch/store-d" -type f -name '*.jsonl' | sort)
backwards=$(printf '%s\n' "$journals" | sort -r)
# shellcheck disable=SC2086
{
    paste -d '\n' $journals > "$out/segment/machines-interleaved"
    paste -d '\n' $backwards > "$out/segment/machines-interleaved-backwards"
    cat $journals > "$out/segment/machines-one-after-another"
}
cut_into "$scratch/export.jsonl" "$out/import" export 8
cut_into "$repo/infra/seed.jsonl" "$out/import" infra-seed 8

board_origin=$scratch/board-origin.git
git_ init -q --bare "$board_origin"
mkdir -p "$scratch/ba" "$scratch/bb"
bead ba board init --remote "$board_origin" --alias team --handle alice
bead bb board join "$board_origin" --alias team --handle bob
bead ba board post general 'Conflict baseline body' --as alice
bt1=$(on ba board post alpha/decisions 'Ship "quoted" \ release? @bob' --as orch-alpha --kind approval --ask bob --ask carol)
br1=$(on bb board reply "$bt1" "$(printf 'Approved by Bob\nline two — ✓ 中文')" --as bob)
br2=$(on ba board reply "$bt1" 'Approved by Carol' --to "$br1" --as carol)
bead ba board reply "$bt1" 'Deploying now' --as orch-alpha
bead bb board ask "$bt1" dave --as bob
bead ba board escalate "$bt1" --as alice
bead bb board inbox --as bob
bead ba board retract "$br2" 'typo' --as carol
bead ba board retract "$br2" --undo --as carol
bead bb board resolve "$bt1" 'shipped' --as bob
bead ba board post ops/alerts 'Offline from A @bob' --kind blocker --ask bob --as alice --offline
bead bb board post ops/alerts 'Offline from B @alice' --kind question --ask alice --as bob --offline
bead ba board sync
bead bb board sync
bead ba board sync
bead ba board inbox --as alice
bead bb board inbox --as bob

bn=0
first_board_seg=
first_board_rep=
multi_file=$out/board_segment/multi-replica
: > "$multi_file"
find "$scratch/store-ba/.boards" -type f -name '*.jsonl' | sort > "$scratch/board-segs"
while IFS= read -r file; do
    bn=$((bn + 1))
    rep=$(basename "$(dirname "$file")")
    seg=$(basename "$file" .jsonl)
    {
        printf '%s/%s\n' "$rep" "$seg"
        cat "$file"
    } > "$out/board_segment/seg-$bn"
    if [ "$bn" -gt 1 ]; then
        printf '\0' >> "$multi_file"
    fi
    cat "$out/board_segment/seg-$bn" >> "$multi_file"
    if [ -z "$first_board_seg" ] && grep -q 'Conflict baseline body' "$file"; then
        first_board_seg=$file
        first_board_rep=$rep
    fi
done < "$scratch/board-segs"
if [ -n "$first_board_seg" ]; then
    {
        printf '0000eeee/000001\n'
        cat "$first_board_seg"
        printf '\0%s/000001\n' "$first_board_rep"
        cat "$first_board_seg"
    } > "$out/board_segment/stray-mismatched"
    first_line=$(head -n 1 "$first_board_seg")
    mutated_line=$(printf '%s\n' "$first_line" | sed 's/Conflict baseline body/conflict-variant/')
    {
        printf '%s/000001\n' "$first_board_rep"
        cat "$first_board_seg"
        printf '%s\n' "$mutated_line"
    } > "$out/board_segment/home-conflict"
fi
cn=0
find "$scratch/store-ba/.boards" "$scratch/store-bb/.boards" -type f -path '*/cursors/*.json' | sort > "$scratch/board-cursors"
while IFS= read -r file; do
    cn=$((cn + 1))
    cp "$file" "$out/board_segment/cursor-$cn"
done < "$scratch/board-cursors"
read_le64() {
    od -An -v -t u1 -j "$2" -N 8 "$1" | awk '
        BEGIN { v = 0; m = 1 }
        { for (i = 1; i <= NF; i++) { v += $i * m; m *= 256 } }
        END { printf "%.0f\n", v }
    '
}
sn=0
find "$scratch/store-ba/.boards" -type f -name 'board-projection' | sort > "$scratch/board-snaps"
while IFS= read -r file; do
    sn=$((sn + 1))
    made_len=$(read_le64 "$file" 24)
    payload_len=$(read_le64 "$file" 32)
    dd if="$file" of="$out/board_segment/snapshot-$sn" bs=1 skip=$((72 + made_len)) count="$payload_len" 2> /dev/null
    magic=$(dd if="$out/board_segment/snapshot-$sn" bs=1 count=4 2> /dev/null)
    [ "$magic" = "BRBD" ] || refuse "snapshot-$sn did not unwrap to BRBD payload"
done < "$scratch/board-snaps"
[ "$sn" -gt 0 ] || refuse "no board-projection snapshot cache was generated"

n=0
for export in "$@"; do
    n=$((n + 1))
    cut_into "$export" "$out/import" "real-$n" 8
done
for target in segment import board_segment; do
    echo "$out/$target: $(find "$out/$target" -type f | wc -l | tr -d ' ') inputs"
done
