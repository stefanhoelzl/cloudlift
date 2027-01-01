#!/bin/bash
# The machine side of cloudlift. Runs as root.
set -euo pipefail

# git comes from a small container: that takes seconds, installing it takes half a minute.
# The version is fixed, because this container handles the user's git credentials.
GIT_IMAGE=alpine/git:v2.56.1@sha256:6b1d697616ee661cada7b2eb3e46202087ccb6aa14cdee2b316b3cf0f2930d06

# Runs a shell script in the git container, in /work. Takes more docker options after the script.
in_git() {
    local script=$1
    shift
    systemctl start docker
    docker run --rm --interactive --volume /work:/work --workdir /work --entrypoint sh "$@" \
        "$GIT_IMAGE" -euc "git config --global --add safe.directory '*'; $script"
}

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
clone)
    # Lines on stdin: address, user, password, ssh options, then the known keys of the server.
    # User and password stay in memory: docker would write its own options to the disk.
    find /work -mindepth 1 -delete
    agent=()
    [ -z "${SSH_AUTH_SOCK:-}" ] || agent=(--volume "$SSH_AUTH_SOCK:/agent" --env SSH_AUTH_SOCK=/agent)
    in_git '
        IFS= read -r url; IFS= read -r user; IFS= read -r password; IFS= read -r ssh
        cat > /tmp/known_hosts
        export user password GIT_TERMINAL_PROMPT=0
        export GIT_SSH_COMMAND="ssh $ssh -o HostKeyAlias=cloudlift-git -o UserKnownHostsFile=/tmp/known_hosts -o StrictHostKeyChecking=yes -o BatchMode=yes -o ConnectTimeout=10"
        if [ -n "$user" ]; then
            git config --global credential.helper "!f() { echo \"username=\$user\"; echo \"password=\$password\"; }; f"
        fi
        timeout 20 git ls-remote --quiet -- "$url" HEAD > /dev/null
        git clone --quiet --no-checkout -- "$url" . < /dev/null
    ' "${agent[@]}"
    ;;
known)
    # Prints which of the commits on stdin exist here.
    in_git 'git cat-file --batch-check="%(objectname) %(objecttype)"' | awk '$2 == "commit" { print $1 }'
    ;;
history)
    # Recreates the local repo: its branches, tags and remotes, and the last commit's files.
    rm -rf /var/tmp/cloudlift-history
    mkdir -p /var/tmp/cloudlift-history
    tar -x --zstd -C /var/tmp/cloudlift-history
    in_git '
        [ -d .git ] || git init --quiet
        [ ! -f /in/shallow ] || cp /in/shallow .git/shallow
        git index-pack --stdin --fix-thin < /in/pack > /dev/null
        git for-each-ref --format="delete %(refname)" | git update-ref --no-deref --stdin
        git update-ref --stdin < /in/refs
        cp /in/HEAD .git/HEAD
        git remote | while read -r name; do git config --remove-section "remote.$name"; done
        git config --get-regexp "^branch\." > /dev/null && git config --name-only --get-regexp "^branch\." | while read -r key; do git config --unset-all "$key" || true; done
        cat /in/config >> .git/config
        [ -z "$(cat /in/has-commit)" ] || git reset --quiet --hard
    ' --volume /var/tmp/cloudlift-history:/in
    rm -rf /var/tmp/cloudlift-history
    ;;
files)
    tar -x --zstd --no-same-owner -C /work
    ;;
delete)
    # NUL-separated paths on stdin. Folders that become empty disappear too, as with git.
    cd /work
    while IFS= read -r -d '' path; do
        rm -f -- "$path"
        rmdir -p --ignore-fail-on-non-empty -- "$(dirname -- "$path")" 2> /dev/null || true
    done
    ;;
synced)
    # Also containers that don't run as root may write. Everything changed after this is a result.
    chmod -R a+rwX /work
    sleep 0.05
    touch /run/cloudlift-synced
    sleep 0.05
    ;;
changed)
    # Stops the job if it still runs, and lists the results NUL-separated.
    docker ps --quiet | xargs --no-run-if-empty docker kill > /dev/null 2>&1 || true
    cd /work
    find . -name .git -prune -o \( -type f -o -type l \) -cnewer /run/cloudlift-synced -printf '%P\0'
    ;;
collect)
    # Sends the files that are named on stdin, NUL-separated.
    cat > /run/cloudlift-wanted
    cd /work
    tar --create --null --no-recursion --hard-dereference --verbatim-files-from \
        --files-from=/run/cloudlift-wanted --use-compress-program='zstd -T0'
    ;;
start)
    # Arguments are NUL-separated on stdin: image, folder, number of variables, variables, command.
    mapfile -d '' -t args
    image=${args[0]} folder=${args[1]} count=${args[2]}
    env=()
    for ((i = 3; i < 3 + count; i++)); do env+=(--env "${args[i]}"); done
    # A repeated start after a lost connection must not fail.
    docker container inspect cloudlift-job > /dev/null 2>&1 && exit 0
    docker run --detach --name cloudlift-job --log-driver json-file \
        --volume /work:/work --workdir "/work/$folder" \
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
