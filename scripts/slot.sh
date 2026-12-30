#!/bin/bash
# Worktrees that stay, for tasks to take turns in.
# Usage: scripts/slot.sh                 list the slots
#        scripts/slot.sh take <branch>   check out a branch, new from main, in a free slot
#        scripts/slot.sh free <slot>     give a slot back once its branch is in main
#        scripts/slot.sh check           print the slots, exit 0 if one can be taken
# They are next to the main checkout, or in the folder that this names, which must exist:
#        git config odla.slots /mnt/fast/odla.worktrees
# There are up to 5, made when needed. To have another number:
#        git config odla.slotCount 3
# odla may be in a directory of a larger repository: a slot is then a worktree of all of
# it, and `take` prints where odla is in there. The main branch is that of `origin`, or else
# `main`. To name another:
#        git config odla.main master
# A slot with a branch is taken; a free one is clean and detached at a commit of main.
# A free one has no `target`: that of the last one freed is kept, and a slot that is
# taken starts with a clone of it, which takes no room on the disk until it changes.
die(){ echo "$*" >&2; exit 1; }
common=$(git -C "$(dirname "$0")" rev-parse --path-format=absolute --git-common-dir) || exit 1
# Where odla is in the repository, such as `tools/odla/`: empty at the root.
prefix=$(git -C "$(dirname "$0")/.." rev-parse --show-prefix) || exit 1
setting(){ git -C "$common" config "$@"; }
main=$(setting odla.main || git -C "$common" symbolic-ref -q --short refs/remotes/origin/HEAD || echo main)
main=${main#origin/}
git -C "$common" show-ref -q --verify "refs/heads/$main" || die "There is no branch $main. Name the main one with: git config odla.main <branch>"
count=$(setting odla.slotCount || echo 5)
[[ $count =~ ^[1-9][0-9]?$ ]] || die "odla.slotCount must be a number from 1 to 99, not '$count'."
if dir=$(setting --type=path odla.slots); then
    [[ $dir == /* ]] || die "odla.slots must be an absolute path, not '$dir'."
    # Made here, it could end up in the mount point of a drive that is not mounted.
    [ -d "$dir" ] || die "$dir, set as odla.slots, does not exist. Mount its drive, or create it."
else
    dir=${common%/.git}.worktrees
fi
cache=$dir/target
branch(){ git -C "$1" symbolic-ref -q --short HEAD; }
dirty(){ [ -n "$(git -C "$1" status --porcelain)" ]; }
merged(){ git -C "$1" merge-base --is-ancestor HEAD "$main"; }
state(){
    if [ ! -e "$1" ]; then echo "not made yet"; return; fi
    local is; is=$(branch "$1") || is=free
    ! dirty "$1" || is="$is, uncommitted changes"
    merged "$1" || is="$is, not in $main"
    echo "$is"
}
# Also those from when there were more, as they can still have work.
list(){ for i in $(seq 99); do [ "$i" -gt "$count" ] && [ ! -e "$dir/slot-$i" ] || echo "slot-$i: $(state "$dir/slot-$i")"; done; }
warm(){
    # A branch from before odla was copied into the repository does not have it.
    [ -d "$1" ] && [ ! -e "$1/target" ] && [ -e "$cache" ] || return 0
    local clone=(-Rp --reflink=always); [ "$(uname)" != Darwin ] || clone=(-Rpc)
    # Where files cannot be cloned, the first to come has it.
    cp "${clone[@]}" "$cache" "$1/target" 2>/dev/null || { rm -rf "$1/target"; mv "$cache" "$1/target"; }
}
keep(){
    [ -e "$1/target" ] || return 0
    # Only the dependencies: our own crates differ per branch, and build in seconds.
    # What old versions of dependencies leave adds up, so start anew at times.
    local core=odla-core
    if (cd "$1" && for profile in dev quick; do cargo clean -q --offline --target-dir target --profile $profile -p odla -p "$core" || exit; done) &&
        [ "$(du -sm "$1/target" | cut -f1)" -lt 4000 ]; then
        rm -rf "$cache"; mv "$1/target" "$cache"
    else
        rm -rf "$1/target"
    fi
}
# Two agents must not take the same slot.
lock(){
    local tries=0
    until mkdir "$common/slot.lock" 2>/dev/null; do
        [ $((tries += 1)) -lt 600 ] || die "Another slot.sh is running. If not, remove $common/slot.lock"
        sleep .1
    done
    trap 'rmdir "$common/slot.lock"' EXIT; trap 'exit 1' INT TERM HUP
}

case $1 in
"") list ;;
check)
    list
    for i in $(seq "$count"); do
        case $(state "$dir/slot-$i") in
        free|"not made yet") exit 0 ;;
        esac
    done
    exit 1 ;;
take)
    [ -n "$2" ] || die "Name the branch, such as feat/something."
    lock; new=; git -C "$common" show-ref -q --verify "refs/heads/$2" || new=1
    for i in $(seq "$count"); do
        slot=$dir/slot-$i
        case $(state "$slot") in
        "not made yet") git -C "$common" worktree add -q --detach "$slot" "$main" || exit 1 ;;
        free) ;;
        *) continue ;;
        esac
        if [ -n "$new" ]; then git -C "$slot" checkout -q --no-track -b "$2" "$main"; else git -C "$slot" checkout -q "$2"; fi || exit 1
        warm "$slot/$prefix"; echo "$slot${prefix:+/${prefix%/}}"; exit
    done
    list >&2; die "No slot is free." ;;
free)
    slot=$dir/$2; [[ $2 == slot-[0-9]* && -e $slot ]] || die "Name the slot, such as slot-1."
    lock
    ! dirty "$slot" || die "$2 has uncommitted changes."
    merged "$slot" || die "$2 has commits that are not in $main."
    was=$(branch "$slot"); git -C "$slot" checkout -q --detach "$main" || exit 1
    [ -z "$was" ] || git -C "$slot" branch -q -d "$was"
    keep "$slot/$prefix" ;;
*) die "Usage: scripts/slot.sh [take <branch> | free <slot> | check]" ;;
esac
