_psbox() {
    local cur=$2 cmd= option= word flags='-h --help --color'
    local commands='run sandbox task list status config mount umount stop install devices check completions help'
    local i positional=0 all=false instance=false options=true
    COMPREPLY=()

    for ((i = 1; i < COMP_CWORD; i++)); do
        word=${COMP_WORDS[i]}
        if [[ -n $option ]]; then
            [[ $word == = ]] || option=
            continue
        fi
        case $word in
            --)
                options=false
                case $cmd in run|task|sandbox) return ;; esac
                positional=$((positional + COMP_CWORD - i - 1))
                break
                ;;
            -i|--instance) instance=true; option=$word ;;
            -i?*|--instance=*) instance=true ;;
            --all) all=true ;;
            --color|-a|--app|-c|--config|--profile|--file|--app-id|--bind|--ro-bind|--task|--at)
                option=$word ;;
            -*) ;;
            *)
                if [[ -z $cmd ]]; then
                    cmd=$word
                else
                    ((++positional))
                fi
                ;;
        esac
    done

    local choices=
    if [[ -n $option ]]; then
        case $option in
            --color) choices='auto always never' ;;
            --file|--bind|--ro-bind|--at) compopt -o default; return ;;
            *) return ;;
        esac
    elif [[ $cur != -* ]] && (( positional == 0 )); then
        case $cmd in
            ''|help) choices=$commands ;;
            completions) choices='bash zsh' ;;
            run|task|status|config|mount|umount|stop|check)
                [[ $all == false ]] || return
                choices=$(command psbox completions sandbox-names 2>/dev/null)
                ;;
        esac
    elif (( positional == 1 )) && [[ $cur != -* || $options == false ]] && [[ $cmd == mount || $cmd == umount ]]; then
        compopt -o default
        return
    fi

    if [[ $options == true && -z $choices && ( -z $cur || $cur == -* ) ]]; then
        case $cmd in
            '') flags+=' -V --version' ;;
            run) flags+=' -i --instance -a --app --exec --create-dirs' ;;
            sandbox) flags+=' -c --config --profile --file --app-id --bind --ro-bind --create-dirs' ;;
            task) flags+=' --create-dirs' ;;
            list) flags+=' --json' ;;
            status) flags+=' -i --instance --json' ;;
            config) flags+=' --task' ;;
            mount) flags+=' -i --instance --at --ro' ;;
            umount) flags+=' -i --instance' ;;
            stop)
                if [[ $all == false && $instance == false ]]; then
                    flags+=' -i --instance'
                    (( positional )) || flags+=' --all'
                fi
                ;;
            install) flags+=' --dry-run -v --verbose' ;;
            devices) flags+=' --all --json' ;;
        esac
        choices=$flags
    fi
    mapfile -t COMPREPLY < <(compgen -W "$choices" -- "$cur")
}
complete -F _psbox psbox
