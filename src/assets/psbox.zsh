#compdef psbox

_psbox() {
    local context state state_descr
    local -a line common args subcommands sandbox names
    local -A opt_args
    common=(
        '(-h --help)'{-h,--help}'[Print help]'
        '--color=[When to use colors]:when:(auto always never)'
    )
    _arguments -s -S -R -A '-*' "$common[@]" \
        '(-V --version)'{-V,--version}'[Print version]' \
        '1:command:->command' '*::argument:->arguments' && return

    if [[ $state == command || $line[1] == help ]]; then
        subcommands=(
            'run:Run an app in a sandbox'
            'sandbox:Run a command in an unnamed sandbox'
            'task:Run a sandbox task'
            'list:List sandboxes'
            'status:Show processes, mounts, and devices'
            'config:Show the sandbox configuration'
            'mount:Attach a host path'
            'umount:Detach a mount'
            'stop:Stop a running sandbox'
            'install:Write desktop and autostart entries'
            'devices:List host devices'
            'check:Check system or sandbox requirements'
            'completions:Print a shell completion script'
            'help:Show command help'
        )
        _describe command subcommands
        return
    fi
    [[ $state == arguments ]] || return 1

    local cmd=$line[1]
    case $cmd in
        run|status|mount|umount|stop)
            args+=('(-i --instance --all)'{-i+,--instance=}'[Named instance]:instance:')
            ;;
    esac
    case $cmd in
        run|task|sandbox) args+=('--create-dirs[Create missing mount sources]') ;;
    esac
    case $cmd in
        run)
            args+=('(-a --app)'{-a+,--app=}'[App to run]:app:' '--exec[Use the supplied command line]')
            ;;
        sandbox)
            args+=(
                '*'{-c+,--config=}'[Set a config key]:key=value:'
                '*--profile=[Start from a profile]:profile:'
                '--file=[Read a config file]:file:_files'
                '--app-id=[Set the portal identity]:desktop entry id:'
                '*--bind=[Share a host path read-write]:path:_files'
                '*--ro-bind=[Share a host path read-only]:path:_files'
            )
            ;;
        list|status) args+=('--json[Print JSON]') ;;
        config) args+=('--task=[Show the configuration for a task]:task:') ;;
        mount)
            args+=('--at=[Destination in the sandbox]:destination:_files' '--ro[Mount read-only]' '2:host path:_files')
            ;;
        umount) args+=('2:mount point:_files') ;;
        stop) args+=('(1 -i --instance)--all[Stop all sandboxes]') ;;
        install)
            args+=('--dry-run[Report what would change]' '(-v --verbose)'{-v,--verbose}'[List up-to-date entries]')
            ;;
        devices) args+=('--all[List every device]' '--json[Print JSON]') ;;
        completions) args+=('1:shell:(bash zsh)') ;;
    esac
    case $cmd in
        run|task|status|config|mount|umount|stop|check) sandbox=('(--all)1:sandbox:->sandbox') ;;
    esac

    _arguments -s -S -R "$common[@]" "$args[@]" "$sandbox[@]" && return
    [[ $state == sandbox ]] || return 1
    names=(${(@f)$(command psbox completions sandbox-names 2>/dev/null)})
    if (( $#names )); then
        compadd -a names
    else
        _arguments -s -S "$common[@]" "$args[@]"
    fi
}

if [[ $funcstack[1] == _psbox ]]; then
    _psbox "$@"
else
    compdef _psbox psbox
fi
