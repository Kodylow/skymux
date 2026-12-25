#!/bin/sh
# Sets up your own SkyMux relay on a Linux server, and ends with a pairing code.
#
#   curl -fsSL https://raw.githubusercontent.com/Kodylow/skymux/main/deploy/install.sh | sudo sh
#
# Uses the server's IP address. To use a domain name that already points to the server:
#
#   curl -fsSL .../install.sh | sudo sh -s -- relay.example.com
#
# The relay also loads Express pages, which it can read, for people who choose one. That needs 1 GB
# of memory, so it stays off on a smaller server. Choose yourself with --express or --no-express.
# Later runs keep what the relay has.
#
# To also let the relay carry calls from Android phones, add --calls and open UDP port 8446 to the
# internet. Later runs keep that choice until you add --no-calls.
#
# To also let devices reach the relay on port 8443, for networks that block or break port 443, add
# --second-port and open TCP port 8443 to the internet. Later runs keep that choice until you add
# --no-second-port.
#
# To add a server in another place to a relay you already have, run this there:
#
#   sudo docker exec skymux-relay add-location
#
# It prints the command for the new server, which uses --join. Later runs keep the two together.
#
# Run it again at any time to upgrade or to pair another device. Pairings are kept.
# From a copy of the repository, `sudo deploy/install.sh --build` builds the image instead of
# downloading it.
#
# What it changes: installs Docker if it's missing, loads Linux's BBR module now and at every
# start, runs one container named skymux-relay with one volume of the same name, and adds the
# command skymux, which runs commands such as `skymux pair` in that container. To undo:
#
#   sudo docker rm -f skymux-relay && sudo docker volume rm skymux-relay
#   sudo rm /etc/modules-load.d/skymux-relay.conf /usr/local/bin/skymux
set -eu

NAME=skymux-relay
OLD=skymux-relay-previous
BBR_CONF=/etc/modules-load.d/skymux-relay.conf
COMMAND=/usr/local/bin/skymux
WAIT_SECONDS=${SKYMUX_WAIT_SECONDS:-120}

say() { printf '%s\n' "$*"; }
fail() {
    printf '\n%s\n' "$*" >&2
    exit 1
}
exists() { docker container inspect "$1" >/dev/null 2>&1; }
label() { docker container inspect -f "{{index .Config.Labels \"$1\"}}" "$NAME" 2>/dev/null || true; }

need_docker() {
    if ! command -v docker >/dev/null 2>&1; then
        [ "$(id -u)" = 0 ] || fail "Docker isn't installed. Run this with sudo to install it."
        say "Installing Docker from get.docker.com"
        script=$(mktemp)
        if ! { curl -fsSL https://get.docker.com -o "$script" && sh "$script" >/dev/null; }; then
            fail "Docker didn't install. Install it from https://docs.docker.com/engine/install/ and run this again."
        fi
        rm -f "$script"
    fi
    docker info >/dev/null 2>&1 || fail "Can't reach Docker. Run this with sudo, and check that Docker is running."
}

# BBR keeps downloads fast when a satellite link drops packets. The container can only use it if
# this server's kernel has it loaded. It must also be loaded at every start of the server, because
# a container that asks for BBR won't start without it.
turn_on_bbr() {
    if [ "$(id -u)" = 0 ] && modprobe tcp_bbr 2>/dev/null; then
        mkdir -p "${BBR_CONF%/*}"
        echo tcp_bbr >"$BBR_CONF"
    fi
    BBR=
    if [ -e "$BBR_CONF" ] && grep -qw bbr /proc/sys/net/ipv4/tcp_available_congestion_control; then
        BBR=bbr
    elif [ "$(cat /proc/sys/net/ipv4/tcp_congestion_control)" != bbr ]; then
        say "This server can't use BBR, so downloads will be slower when the plane's link drops data."
        say "See https://github.com/Kodylow/skymux/blob/main/deploy/README.md#speed"
    fi
}

# The apps tell people to run `skymux pair` on their server. A SkyMux that is already there stays.
add_command() {
    PAIR="sudo docker exec $NAME pair"
    [ -w "${COMMAND%/*}" ] || return 0
    if [ -e "$COMMAND" ] || [ -L "$COMMAND" ]; then
        grep -qs "docker exec $NAME" "$COMMAND" || return 0
    elif command -v skymux >/dev/null 2>&1; then
        return 0
    fi
    cat >"$COMMAND" <<EOF
#!/bin/sh
# Runs a command in the SkyMux relay on this server, such as: skymux pair
case \${1:-} in
'' | -*)
    echo "skymux pair makes a code for another device."
    echo "More: https://github.com/Kodylow/skymux/blob/main/deploy/README.md"
    exit ;;
esac
[ "\$(id -u)" = 0 ] || [ -w /var/run/docker.sock ] || exec sudo "\$0" "\$@"
if [ "\$(docker container inspect -f '{{.State.Running}}' $NAME 2>/dev/null)" = false ]; then
    echo "The relay is stopped. Start it: sudo docker start $NAME" >&2
    exit 1
fi
exec docker exec $NAME "\$@"
EOF
    chmod 755 "$COMMAND"
    PAIR="skymux pair"
}

is_public_ipv4() {
    case $1 in
    '' | *[!0-9.]*) return 1 ;;
    0.* | 10.* | 127.* | 169.254.* | 192.168.* | 172.1[6-9].* | 172.2[0-9].* | 172.3[01].*) return 1 ;;
    100.6[4-9].* | 100.[7-9][0-9].* | 100.1[01][0-9].* | 100.12[0-7].*) return 1 ;;
    esac
}

public_ip() {
    ip=$(ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p')
    # Many clouds give the server only a private address, so ask an outside service.
    is_public_ipv4 "$ip" || ip=$(curl -4fsS -m 10 https://checkip.amazonaws.com 2>/dev/null || true)
    is_public_ipv4 "$ip" && printf '%s' "$ip"
}

# A domain name chosen earlier is kept. An IP address is looked up again, because it can change.
choose_address() {
    [ -z "$ADDRESS" ] || return 0
    case $(label dev.skymux.address) in
    *[!0-9.]*) ADDRESS=$(label dev.skymux.address) ;;
    *) ADDRESS=$(public_ip) || fail "Can't find this server's public IP address. Run this again with a domain name or address at the end." ;;
    esac
}

# A new relay loads Express pages if the server has the memory. An existing one stays as it is.
express_as_before() {
    if exists "$NAME"; then
        label dev.skymux.express
    elif [ "$(sed -n 's/^MemTotal: *\([0-9]*\) kB$/\1/p' /proc/meminfo)" -ge 900000 ]; then
        printf 1
    else
        say "This server has under 1 GB of memory, so the relay won't load Express pages." >&2
    fi
}

ask_for_key() {
    KEY=${SKYMUX_JOIN_KEY:-}
    [ -z "$KEY" ] || return 0
    # Standard input may be this script.
    { : </dev/tty; } 2>/dev/null || fail "Run this in a terminal, because it asks for the key of $JOIN."
    printf 'Key of the relay at %s: ' "$JOIN" >/dev/tty
    stty -echo </dev/tty
    trap 'stty echo </dev/tty; exit 1' INT TERM
    IFS= read -r KEY </dev/tty || true
    stty echo </dev/tty
    trap - INT TERM
    printf '\n' >/dev/tty
}

# The key goes into the volume and nowhere else, so `docker inspect` doesn't show it.
join() {
    printf '%s\n' "$KEY" | docker run --rm -i -v "$NAME:/data" --cap-drop ALL \
        --security-opt no-new-privileges:true --entrypoint join "$IMAGE" "$JOIN" || exit 1
    KEY=
}

# Prints only what went wrong.
start() {
    # The browser for Express pages needs a place for its files, and room beside the relay.
    memory=512m threads=512
    [ -z "$EXPRESS" ] || memory=1g threads=1024
    # shellcheck disable=SC2069
    docker run -d --name "$NAME" --restart unless-stopped \
        --label "dev.skymux.address=$ADDRESS" --label "dev.skymux.bbr=$BBR" \
        --label "dev.skymux.express=$EXPRESS" --label "dev.skymux.calls=$CALLS" \
        --label "dev.skymux.second-port=$SECOND_PORT" \
        ${BBR:+--sysctl net.ipv4.tcp_congestion_control=bbr} \
        -e "SKYMUX_ADDRESS=$ADDRESS" \
        ${SKYMUX_ACME_CA:+-e "SKYMUX_ACME_CA=$SKYMUX_ACME_CA"} \
        ${CALLS:+-e SKYMUX_CALLS_LISTEN=0.0.0.0:8446 -p 8446:8446/udp} \
        ${SECOND_PORT:+-e SKYMUX_PUBLIC_PORTS=443,8443 -p 8443:8443} \
        -v "$NAME:/data" -p 80:8080 -p 443:8443 \
        --read-only --cap-drop ALL --security-opt no-new-privileges:true \
        --memory "$memory" --pids-limit "$threads" ${EXPRESS:+--tmpfs /tmp:size=512m} \
        "$IMAGE" 2>&1 >/dev/null
}

wait_until_ready() {
    end=$(($(date +%s) + WAIT_SECONDS))
    until docker exec "$NAME" healthy >/dev/null 2>&1; do
        [ "$(date +%s)" -lt "$end" ] || return 1
        sleep 1
    done
}

put_back_previous() {
    trap - INT TERM
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    docker rename "$OLD" "$NAME"
    docker start "$NAME" >/dev/null
}

why_not_started() {
    case $1 in
    *"address already in use"* | *"port is already allocated"*)
        say "Another program on this server is using port 80 or 443${SECOND_PORT:+, or 8443}${CALLS:+, or UDP port 8446}. The relay needs them. Stop it, then run this again." ;;
    *) say "Docker couldn't start the relay: $1" ;;
    esac
}

why_not_ready() {
    cat <<EOF
The relay is running, but $ADDRESS isn't working over HTTPS yet.
Usually ports 80 and 443 are closed. Open both for incoming TCP in your cloud provider's firewall.
With a domain name, check that it points to this server. Then run this again.
EOF
    reason=$(docker logs "$NAME" 2>&1 | sed -n 's/\\"/'"'"'/g; s/.*"error":"\([^"]*\)".*/\1/p' | tail -n 1)
    [ -n "$reason" ] || reason=$(docker exec "$NAME" healthy 2>&1 || true)
    [ -z "$reason" ] || printf '\nLast error: %s\n' "$reason"
}

main() {
    ADDRESS=
    EXPRESS=keep
    CALLS=keep
    SECOND_PORT=keep
    JOIN=
    build=
    while [ $# -gt 0 ]; do
        arg=$1
        shift
        case $arg in
        --join)
            [ $# -gt 0 ] || fail "Add the address of the relay to join after --join."
            JOIN=${1#https://} JOIN=${JOIN%/}
            shift
            ;;
        --build) build=1 ;;
        --express) EXPRESS=1 ;;
        --no-express) EXPRESS= ;;
        --calls) CALLS=1 ;;
        --no-calls) CALLS= ;;
        --second-port) SECOND_PORT=1 ;;
        --no-second-port) SECOND_PORT= ;;
        -*) fail "Unknown option $arg" ;;
        *) ADDRESS=${arg#https://} ADDRESS=${ADDRESS%/} ;;
        esac
    done
    [ "$(uname -s)" = Linux ] || fail "Run this on the Linux server that will be your relay."
    [ -z "$JOIN" ] || ask_for_key
    need_docker

    # An earlier run that was cut off can leave only the set-aside container.
    if exists "$OLD" && ! exists "$NAME"; then docker rename "$OLD" "$NAME"; fi
    choose_address
    [ "$EXPRESS" != keep ] || EXPRESS=$(express_as_before)
    [ "$CALLS" != keep ] || CALLS=$(label dev.skymux.calls)
    [ "$SECOND_PORT" != keep ] || SECOND_PORT=$(label dev.skymux.second-port)
    tag=latest
    [ -z "$EXPRESS" ] || tag=express
    IMAGE=${SKYMUX_IMAGE:-ghcr.io/kodylow/skymux-relay:$tag}
    turn_on_bbr

    if [ -n "$build" ]; then
        IMAGE=skymux-relay:$tag
        say "Building the relay, which takes a few minutes"
        docker build -q -f "$(dirname "$0")/Dockerfile" ${EXPRESS:+--target express} \
            -t "$IMAGE" "$(dirname "$0")/.." >/dev/null
    elif [ -z "${SKYMUX_IMAGE:-}" ]; then
        say "Downloading the relay"
        docker pull -q "$IMAGE" >/dev/null || fail "Can't download $IMAGE."
    fi

    [ -z "$JOIN" ] || join
    if [ -z "$JOIN" ] &&
        [ "$(docker container inspect -f '{{.Image}}' "$NAME" 2>/dev/null)" = "$(docker image inspect -f '{{.Id}}' "$IMAGE")" ] &&
        [ "$(label dev.skymux.address)" = "$ADDRESS" ] && [ "$(label dev.skymux.bbr)" = "$BBR" ] &&
        [ "$(label dev.skymux.calls)" = "$CALLS" ] &&
        [ "$(label dev.skymux.second-port)" = "$SECOND_PORT" ] &&
        docker exec "$NAME" healthy >/dev/null 2>&1; then
        say "The relay is up to date"
        add_command
        exec docker exec "$NAME" pair
    fi

    upgrade=
    if exists "$NAME"; then
        if docker exec "$NAME" healthy >/dev/null 2>&1; then upgrade=1; fi
        docker rm -f "$OLD" >/dev/null 2>&1 || true
        trap 'put_back_previous; exit 1' INT TERM
        docker stop "$NAME" >/dev/null
        docker rename "$NAME" "$OLD"
    fi

    say "Starting the relay at $ADDRESS and getting its HTTPS certificate, which can take 2 minutes"
    problem=
    if ! error=$(start); then
        problem=$(why_not_started "$error")
        docker rm -f "$NAME" >/dev/null 2>&1 || true
    elif ! wait_until_ready; then
        problem=$(why_not_ready)
    fi

    # Go back if the old relay worked, or if the new one couldn't even start.
    if [ -n "$problem" ] && exists "$OLD" && { [ -n "$upgrade" ] || ! exists "$NAME"; }; then
        put_back_previous || true
        fail "$problem

The relay from before this run has been put back."
    fi
    trap - INT TERM
    docker rm -f "$OLD" >/dev/null 2>&1 || true
    [ -z "$problem" ] || fail "$problem"
    if [ -n "$EXPRESS" ] && docker logs "$NAME" 2>&1 | grep -q "Express cannot run scripts"; then
        say "Express works, except for pages that need scripts. They need Linux 6.2 or later."
    fi
    [ -z "$CALLS" ] || say "For calls, open UDP port 8446 in your cloud provider's firewall."
    [ -z "$SECOND_PORT" ] || say "For the second port, open TCP port 8443 there too."
    if [ -n "$JOIN" ]; then
        say "This relay now works together with the one at $JOIN. Devices paired with either use both."
        return
    fi
    add_command
    docker exec "$NAME" pair
    say "  To pair another device: $PAIR"
    # The certificate may have come through port 80, so 443 can still be closed.
    say "  If a device can't connect, open port 443 for incoming TCP in your cloud provider's firewall."
}

main "$@"
