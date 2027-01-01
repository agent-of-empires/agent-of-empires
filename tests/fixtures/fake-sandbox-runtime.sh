#!/bin/sh
set -eu
root=@ROOT@
find_resource() {
    if [ -d "$root/resources/$1" ]; then
        resource="$root/resources/$1"
        return 0
    fi
    for candidate in "$root"/resources/*; do
        [ -d "$candidate" ] || continue
        if [ "$(cat "$candidate/name")" = "$1" ]; then
            resource="$candidate"
            return 0
        fi
    done
    # As Docker and as Apple Container say it.
    echo "Error: No such container: $1, container not found: $1" >&2
    return 1
}
# One `-e` value or env-file entry; a bare name takes the caller's value, if it has one.
set_env() {
    case "$1" in
        ''|'#'*) ;;
        *=*) printf '%s\n' "$1" ;;
        *) if printenv "$1" > /dev/null; then printf '%s=%s\n' "$1" "$(printenv "$1")"; fi ;;
    esac
}
list_env() {
    sep=
    printf '['
    while IFS= read -r line || [ -n "$line" ]; do
        printf '%s"%s"' "$sep" "$(printf '%s' "$line" | sed 's/[\\"]/\\&/g')"
        sep=,
    done
    printf ']'
}
# Explicit local store selection must address this fixture's store, not just the same names.
case "$0:${1-}" in
    */podman:--remote=false)
        shift
        while [ "$#" -gt 0 ]; do
            case "$1" in
                --root) [ "$2" = "$root/resources" ] || exit 64; shift 2 ;;
                --runroot) [ "$2" = "$root/runroot" ] || exit 64; shift 2 ;;
                --storage-driver) [ "$2" = overlay ] || exit 64; shift 2 ;;
                --storage-opt) shift 2 ;;
                *) break ;;
            esac
        done ;;
esac
printf '%s\n' "$*" >> "$root/calls"
case "$0:$1" in
    */container:system) exit 0 ;;
    */container:logs) find_resource "$2"; exit ;;
    */container:inspect)
        find_resource "$2" || exit 1
        id=${resource##*/}
        status=stopped
        if [ "$(cat "$resource/running")" = true ]; then status=running; fi
        providers=$(sed 's/"/\\"/g' "$resource/providers" 2>/dev/null || true)
        printf '[{"id":"%s","status":"%s","configuration":{"id":"%s","platform":{"os":"linux","architecture":"arm64"},"labels":{' "$id" "$status" "$id"
        printf '"com.agent-of-empires.sandbox-store-generation":"%s",' "$(cat "$resource/generation")"
        if [ -n "$providers" ]; then
            printf '"com.agent-of-empires.provider-inputs":"%s",' "$providers"
        fi
        if [ -e "$resource/shared" ]; then
            printf '"com.agent-of-empires.shared-credential-mounts":"%s",' "$(cat "$resource/shared")"
        fi
        if [ -e "$resource/switch" ]; then
            printf '"com.agent-of-empires.switch":"%s",' "$(cat "$resource/switch")"
        fi
        printf '"com.agent-of-empires.agent-tool":"%s"},' "$(cat "$resource/agent")"
        if [ ! -e "$resource/env" ]; then echo OTHER=1 > "$resource/env"; fi
        mounts=$(cat "$resource/mounts" 2>/dev/null || echo '[]')
        printf '"initProcess":{"environment":%s,"workingDirectory":"%s"},"mounts":%s}}]\n' \
            "$(list_env < "$resource/env")" "$(cat "$resource/workdir")" "$mounts"
        exit ;;
    */container:image)
        printf '[{"variants":[{"platform":{"os":"linux","architecture":"arm64"},"config":{"config":{}}}]}]\n'
        exit ;;
    */container:delete) set -- rm "$2" "${3-$2}" ;;
esac
case "$1" in
    image)
        [ "$2" = inspect ]
        if [ -e "$root/no-image" ] && [ "$#" -eq 3 ]; then echo 'No such image' >&2; exit 1; fi
        case "$*" in *Config.Env*) cat "$root/image-config" 2>/dev/null || echo '[null,null]' ;; esac ;;
    volume) [ "$2" = ls ]; exit 0 ;;
    ps)
        for candidate in "$root"/resources/*/name; do
            if [ -e "$candidate" ]; then cat "$candidate"; echo; fi
        done ;;
    exec)
        shift
        while [ "$#" -gt 0 ]; do
            case "$1" in
                -i|-t|-it) shift ;;
                -w|--workdir|-e|--env|--env-file|-u|--user) shift 2 ;;
                *) break ;;
            esac
        done
        find_resource "$1" || exit 1
        shift
        case "$1" in
            claude-agent-acp|*/claude-agent-acp)
                [ -x "$root/provider-adapter" ] || exit 1
                shift; exec "$root/provider-adapter" "$resource" "$@" ;;
            sh|bash|/bin/sh|/bin/bash)
                case "$*" in
                    *version*|*"command -v"*) printf '%s\n' '99.0.0'; exit 0 ;;
                esac ;;
        esac
        if [ -x "$root/terminal-adapter" ]; then
            exec "$root/terminal-adapter" "$resource" "$@"
        fi
        exit 1 ;;
    --version) echo 'Docker version 29.0.0' ;;
    info)
        case "$0:$*" in
            */podman:*ServiceIsRemote*) echo false ;;
            */podman:*GraphRoot*)
                [ ! -e "$root/podman-store-unavailable" ] || exit 1
                printf '%s\n' "$root/resources" "$root/runroot" overlay '{}' ;;
        esac ;;
    version) exit 0 ;;
    run)
        if [ "${2-}" = --help ]; then exit 0; fi
        shift
        name= workdir= generation= agent= fingerprint= providers= shared= switch=
        : > "$root/run-env"
        : > "$root/run-args"
        # What `containers.conf` adds, which no argument asks for.
        if [ -e "$root/unseen-env" ]; then cat "$root/unseen-env" > "$root/run-env"; fi
        while [ "$#" -gt 0 ]; do
            case "$1" in
                --name) name=$2; shift 2 ;;
                -e) set_env "$2" >> "$root/run-args"; shift 2 ;;
                --env-file)
                    while IFS= read -r line || [ -n "$line" ]; do
                        set_env "$line"
                    done < "$2" >> "$root/run-env"
                    shift 2 ;;
                -w) workdir=$2; shift 2 ;;
                --label)
                    case "$2" in
                        com.agent-of-empires.sandbox-store-generation=*) generation=${2#*=} ;;
                        com.agent-of-empires.agent-tool=*) agent=${2#*=} ;;
                        com.agent-of-empires.mount-fingerprint=*) fingerprint=${2#*=} ;;
                        com.agent-of-empires.shared-credential-mounts=*) shared=${2#*=} ;;
                        com.agent-of-empires.provider-inputs=*) providers=${2#*=} ;;
                        com.agent-of-empires.workspace-root=*) wsroot=${2#*=} ;;
                        com.agent-of-empires.switch=*) switch=${2#*=} ;;
                    esac
                    shift 2 ;;
                *) shift ;;
            esac
        done
        # As Docker lists them: env files first, then every `-e`, which outranks them.
        cat "$root/run-args" >> "$root/run-env"
        [ -n "$name" ]
        if find_resource "$name" 2>/dev/null; then
            echo 'name already in use' >&2
            exit 1
        fi
        fails=$(cat "$root/run-fails" 2>/dev/null || true)
        if [ "$fails" = create ]; then echo 'invalid argument' >&2; exit 125; fi
        case "$0" in
            */container) id=$name ;;
            *) id=$(cat "$root/next-id") ;;
        esac
        resource="$root/resources/$id"
        mkdir "$resource"
        printf '%s' "$name" > "$resource/name"
        printf '%s' "$workdir" > "$resource/workdir"
        printf '%s' "$generation" > "$resource/generation"
        printf '%s' "$agent" > "$resource/agent"
        printf '%s' "$fingerprint" > "$resource/fingerprint"
        printf '%s' "$providers" > "$resource/providers"
        if [ -n "$shared" ]; then printf '%s' "$shared" > "$resource/shared"; fi
        if [ -n "$switch" ]; then printf '%s' "$switch" > "$resource/switch"; fi
        mv "$root/run-env" "$resource/env"
        if [ -e "$root/unseen-mounts" ]; then cp "$root/unseen-mounts" "$resource/mounts"; fi
        if [ -n "${wsroot+x}" ]; then printf '%s' "$wsroot" > "$resource/root"; fi
        if [ "$fails" = start ]; then
            printf '%s' false > "$resource/running"
            : > "$resource/never-started"
            echo 'port is already allocated' >&2
            exit 125
        fi
        printf '%s' true > "$resource/running"
        if [ "$fails" = exit ]; then printf '%s' false > "$resource/running"; fi
        printf '%s\n' "$id"
        ;;
    container)
        [ "$2" = inspect ]
        for target do :; done
        find_resource "$target" || exit 1
        id=${resource##*/}
        if [ "$#" -eq 3 ]; then
            mounts=$(cat "$resource/mounts" 2>/dev/null || echo '[]')
            printf '[{"Id":"%s","State":{"Running":true},"Mounts":%s}]\n' "$id" "$mounts"
        else
            case "$4" in
                '{{.Id}}') printf '%s\n' "$id" ;;
                '{{.State.Running}}')
                    if [ -e "$resource/first-running-result" ]; then
                        first=$(cat "$resource/first-running-result")
                        rm "$resource/first-running-result"
                        if [ "$first" = error ]; then echo 'fixture inspect unavailable' >&2; exit 1; fi
                        printf '%s' "$first"
                    else
                        cat "$resource/running"
                    fi ;;
                '{{.State.StartedAt}}')
                    if [ -e "$resource/never-started" ]; then
                        echo 0001-01-01T00:00:00Z
                    else
                        echo 2026-01-01T00:00:00Z
                    fi ;;
                '{{.Config.WorkingDir}}') cat "$resource/workdir" ;;
                *sandbox-store-generation*) cat "$resource/generation" ;;
                *agent-tool*) cat "$resource/agent" ;;
                '{{.Id}}|{{json (index .Config.Labels "com.agent-of-empires.switch")}}')
                    if [ -e "$resource/switch" ]; then
                        printf '%s|"%s"\n' "$id" "$(cat "$resource/switch")"
                    else
                        printf '%s|null\n' "$id"
                    fi ;;
                *empires.switch*) cat "$resource/switch" 2>/dev/null || true ;;
                *mount-fingerprint*) cat "$resource/fingerprint" ;;
                *shared-credential-mounts*) cat "$resource/shared" 2>/dev/null || true ;;
                *provider-inputs*) cat "$resource/providers" 2>/dev/null || true ;;
                '{{.Image}}') echo image-id ;;
                '{{json .Config.Env}}')
                    if [ ! -e "$resource/env" ]; then echo null; exit 0; fi
                    list_env < "$resource/env"
                    echo ;;
                '{{json .Config.Labels}}')
                    if [ -e "$resource/root" ]; then
                        printf '{"com.agent-of-empires.workspace-root":"%s"}\n' "$(cat "$resource/root")"
                    else
                        echo null
                    fi ;;
                *) echo 'unsupported inspect format' >&2; exit 64 ;;
            esac
        fi
        ;;
    start)
        find_resource "$2" || exit 1
        if [ ! -e "$resource/exits" ]; then printf '%s' true > "$resource/running"; fi
        ;;
    stop)
        for target do :; done
        find_resource "$target" || exit 1
        printf '%s' false > "$resource/running"
        ;;
    rename)
        if find_resource "$3" 2>/dev/null; then echo 'name already in use' >&2; exit 1; fi
        find_resource "$2" || exit 1
        printf '%s' "$3" > "$resource/name"
        ;;
    rm)
        for target do :; done
        find_resource "$target" || exit 1
        if [ -e "$root/deny-remove" ]; then
            echo 'fixture removal refused' >&2
            exit 1
        fi
        rm -r "$resource"
        ;;
    *) echo 'unsupported runtime command' >&2; exit 64 ;;
esac
