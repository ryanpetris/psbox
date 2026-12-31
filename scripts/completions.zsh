# Exercise the installed scripts through each shell's line editor.
emulate -LR zsh
set -eu
zmodload zsh/zpty

target=${CARGO_TARGET_DIR:-target}
export PATH="${target:a}/debug:$PATH"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
cd "$work"
export XDG_CONFIG_HOME=$work INPUTRC=/dev/null
mkdir -p psbox/sandboxes 'test dir/child' functions
"$path[1]/psbox" completions bash > functions/psbox.bash
"$path[1]/psbox" completions zsh > functions/_psbox

# Ctrl-] prints the buffer between delimiters and clears it without running it.
check() {
    local output actual
    zpty -wn shell "psbox $1"$'\t\035'
    zpty -r shell output "*"$'\037'
    actual=${${output##*$'\036'}%$'\037'}
    if [[ $actual != "psbox $2" ]]; then
        print -ru2 -- "$mode: expected 'psbox $2', got '$actual'"
        print -ru2 -- "$output"
        exit 1
    fi
}

for mode in autoload source bash; do
    touch psbox/sandboxes/browser.jsonnet
    if [[ $mode == bash ]]; then
        zpty shell exec bash --noprofile --norc -i
        zpty -w shell 'unset HISTFILE; PS1=; source functions/psbox.bash'
        zpty -w shell 'capture() { printf "\036%s\037" "$READLINE_LINE"; READLINE_LINE=; READLINE_POINT=0; }'
        zpty -w shell 'bind -x "\"\C-]\":capture"; printf RE"AD"Y'
    else
        zpty shell exec zsh -dfi
        zpty -w shell 'unset HISTFILE; PS1=; fpath=("$PWD/functions" $fpath); autoload -Uz compinit; compinit -u -D'
        if [[ $mode == source ]]; then
            zpty -w shell 'source <(psbox completions zsh)'
        fi
        zpty -w shell 'capture() { zle -I; printf "\036%s\037" "$BUFFER"; BUFFER=; }'
        zpty -w shell 'zle -N capture; bindkey "^]" capture; bindkey "^I" complete-word; printf RE"AD"Y'
    fi
    zpty -r shell startup '*READY'

    check 'stop ' 'stop browser '
    mv psbox/sandboxes/{browser,editor}.jsonnet
    check 'stop ' 'stop editor '
    check 'stop --all ed' 'stop --all ed'
    check 'stop editor --al' 'stop editor --al'
    check 'stop --al' 'stop --all '
    check 'sta' 'status '
    check 'completions zs' 'completions zsh '
    check '--color ne' '--color never '
    check '--color=auto run -i work ed' '--color=auto run -i work editor '
    check 'stop --color never ed' 'stop --color never editor '
    check 'run --app=main ed' 'run --app=main editor '
    check 'sandbox --bind tes' 'sandbox --bind test\ dir/'
    check 'mount editor tes' 'mount editor test\ dir/'
    check 'sandbox --file test\ dir/ch' 'sandbox --file test\ dir/child/'
    check 'run editor -- --ex' 'run editor -- --ex'
    rm psbox/sandboxes/editor.jsonnet
    check 'stop ' 'stop -'
    zpty -d shell
done
