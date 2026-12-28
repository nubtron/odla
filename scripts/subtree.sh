#!/bin/bash
# Exchanges changes with odla when it is in a directory of a larger repository.
# Usage: scripts/subtree.sh pull [ref]      merge the changes of odla, from main or [ref]
#        scripts/subtree.sh push <branch>   push the commits here that change odla, as a
#                                           branch of odla's repository, with their messages
# That repository is github.com/nubtron/odla, or another, such as a fork, that the file
# .odla-subtrees at the root of this one names for the directory. Commit it, for all to have:
#        [subtree "tools/odla"]
#            remote = https://github.com/me/odla.git
die(){ echo "$*" >&2; exit 1; }
cd "$(dirname "$0")/.." || exit 1
prefix=$(git rev-parse --show-prefix) && top=$(git rev-parse --show-toplevel) || exit 1
prefix=${prefix%/}; [ -n "$prefix" ] || die "odla is at the root of this repository: use git pull and git push."
cd "$top" || exit 1
remote=https://github.com/nubtron/odla.git
config=.odla-subtrees
[ -e "$config" ] || config=.odle-subtrees
if [ -e "$config" ]; then
    set=$(git config -f "$config" "subtree.$prefix.remote")
    # 1 is for one that is not set; do not go to the wrong repository after a mistake.
    case $? in 0) remote=$set ;; 1) ;; *) die "Cannot read $config." ;; esac
fi

case $1 in
pull)
    # Go on as it was added, as Git finds false conflicts when the two are mixed. Only
    # the commit that adds it with its whole history has this line.
    squash=--squash
    ! git log -1 --format=%B --grep="^git-subtree-dir: $prefix/*\$" | grep -q ^git-subtree-mainline: || squash=
    exec git subtree pull $squash --prefix "$prefix" "$remote" "${2:-main}" -m "Update odla in $prefix" ;;
push)
    [ -n "$2" ] || die "Name the branch to push to, such as fix/something."
    [ "$2" != main ] || die "Push to a branch other than main, to open a pull request from."
    # A squashed update names the commit of odla it is from, which a new clone lacks.
    git fetch -q "$remote" main || exit 1
    commit=$(git subtree split -q --prefix "$prefix") || exit 1
    new=$(git log --format='  %h %s' "FETCH_HEAD..$commit") || exit 1
    [ -n "$new" ] || die "Nothing here is new to odla."
    echo "Pushing to $2 of $remote:"; echo "$new"
    git push "$remote" "$commit:refs/heads/$2" ;;
*) die "Usage: scripts/subtree.sh [pull [ref] | push <branch>]" ;;
esac
