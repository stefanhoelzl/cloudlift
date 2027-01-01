#!/bin/bash
# The machine side of cloudlift. Runs as root.
set -euo pipefail

case "$1" in
setup)
    # Runs before Docker starts. All containers, also those the job starts itself, share one
    # memory limit slightly below the machine's total, so that a job can't easily freeze it.
    total=$(awk '/^MemTotal:/ { print $2 }' /proc/meminfo)
    reserve=$((total / 20))
    [ "$reserve" -ge 307200 ] || reserve=307200
    mkdir -p /etc/docker /etc/systemd/system /work
    printf '[Slice]\nMemoryMax=%sK\n' "$((total - reserve))" > /etc/systemd/system/cloudlift.slice
    echo '{"cgroup-parent": "cloudlift.slice"}' > /etc/docker/daemon.json
    # The ECS agent of the machine image is not needed.
    systemctl mask --no-block ecs.service || true
    systemctl daemon-reload
    ;;
reset-watchdog)
    # Start the new countdown before stopping the old one: there is never a moment without one.
    exec 9> /run/cloudlift-watchdog.lock
    flock 9
    new="cloudlift-watchdog-$(date +%s%N)"
    systemd-run --quiet --unit="$new" --on-active="$2" --timer-property=AccuracySec=1s \
        --property=DefaultDependencies=no systemctl poweroff --force --force
    systemctl list-units --plain --no-legend 'cloudlift-watchdog*.timer' | while read -r unit _; do
        [ "$unit" = "$new.timer" ] || systemctl stop "$unit"
    done
    ;;
pull)
    systemctl start docker
    docker pull --quiet "$2" > /dev/null
    docker image inspect --format '{{if .RepoDigests}}{{index .RepoDigests 0}}{{else}}{{.Id}}{{end}}' "$2"
    ;;
start)
    # Arguments are NUL-separated on stdin: image, number of variables, variables, command.
    mapfile -d '' -t args
    image=${args[0]} count=${args[1]}
    env=()
    for ((i = 2; i < 2 + count; i++)); do env+=(--env "${args[i]}"); done
    # A repeated start after a lost connection must not fail.
    docker container inspect cloudlift-job > /dev/null 2>&1 && exit 0
    docker run --detach --name cloudlift-job --log-driver json-file \
        --volume /work:/work --workdir /work \
        --volume /var/run/docker.sock:/var/run/docker.sock \
        "${env[@]}" --entrypoint "${args[i]}" "$image" "${args[@]:i+1}" > /dev/null
    ;;
output)
    # Repeats the whole output from the beginning; cloudlift skips what it already has.
    exec docker logs --follow cloudlift-job
    ;;
wait)
    docker wait cloudlift-job
    ;;
*)
    echo "unknown command: $1" >&2
    exit 64
    ;;
esac
