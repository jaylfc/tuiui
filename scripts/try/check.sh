#!/bin/bash
# Does an update of tuiui keep its systemd user units right, on a real systemd?
#
#   1. run this script as root in a THROWAWAY container with systemd
#   2. reboot the container
#   3. run the same command again
#
# It makes two users, one with tuiui 0.2.19 and one with 0.3.3, starts an app in
# each, updates both to the new build, and looks at the units before and after
# the reboot. It prints ok or FAIL per step and ends with 1 on any FAIL.
# It downloads nothing. The files old-*.tar.gz and new.tar.gz lie next to it.
set -u
cd "$(dirname "$(readlink -f "$0")")" || exit 2
STATE=/var/lib/tuiui-service-check
die() { echo "refused: $*" >&2; exit 2; }

[ "$(id -u)" = 0 ] || die "run it as root"
kind=$(systemd-detect-virt --container 2>/dev/null) || die "this is not a container"
[ "$(ps -o comm= -p 1)" = systemd ] || die "systemd is not running this container"
for u in tuiui-a tuiui-b; do
    [ -d $STATE ] || ! id $u >/dev/null 2>&1 || die "user $u is there already"
done

fails=0
ok() { echo "ok    $*"; }
bad() { echo "FAIL  $*"; fails=$((fails + 1)); }
# is WHAT GOT WANTED
is() { if [ "$2" = "$3" ]; then ok "$1 ($2)"; else bad "$1: '$2', wanted '$3'"; fi; }
# yes WHAT COMMAND...
yes_() { local w=$1; shift; if "$@" >/tmp/out 2>&1; then ok "$w"; else bad "$w: $(tail -c 300 /tmp/out)"; fi; }
# Try COMMAND for up to SECS seconds.
within() { local n=$(($1 * 5)); shift; while ! "$@" >/dev/null 2>&1; do n=$((n - 1)); [ $n -gt 0 ] || return 1; sleep 0.2; done; }

# Run a command line as user $U, the way a login would.
as() {
    runuser -u "$U" -- env -i HOME="/home/$U" USER="$U" LOGNAME="$U" SHELL=/bin/bash TERM=xterm-256color LANG=C.UTF-8 \
        XDG_RUNTIME_DIR="/run/user/$(id -u "$U")" PATH="/home/$U/.local/bin:/usr/bin:/bin" bash -c "cd; $1"
}
# When this container was started.
booted() { systemctl show -p UserspaceTimestampMonotonic -p UserspaceTimestamp --value | paste -sd" " -; }
prop() { as "systemctl --user show -p $2 --value $1"; }
APP=tuiui-apphost.service
SEATS=tuiui-seats.service
units() { # WHEN: both units are as they should be
    is "$U $1: $APP" "$(as "systemctl --user is-active $APP") $(as "systemctl --user is-enabled $APP")" "active enabled"
    is "$U $1: $SEATS enabled" "$(as "systemctl --user is-enabled $SEATS")" enabled
    is "$U $1: $APP needs a reload" "$(prop $APP NeedDaemonReload)" no
    is "$U $1: $SEATS needs a reload" "$(prop $SEATS NeedDaemonReload)" no
    is "$U $1: systemd knows the new memory rule" "$(prop $APP OOMPolicy) $(prop $SEATS OOMPolicy)" "continue continue"
}
running() { [ -n "$1" ] && kill -0 "$1" 2>/dev/null; }
app_pid() { cat "/home/$U/$1.pid" 2>/dev/null; }
finish() {
    if [ $fails -gt 0 ]; then
        for U in tuiui-a tuiui-b; do
            echo "== $U"; as "systemctl --user --no-pager status $APP $SEATS | head -n 40; grep -a service: tuiui-debug.log | tail -n 20"
        done
    fi
    echo "$1: $fails FAIL"
    [ $fails = 0 ]; exit
}

echo "container: $kind, $(. /etc/os-release; echo "$PRETTY_NAME"), $(systemctl --version | head -n 1)"

if [ ! -d $STATE ]; then
    mkdir -p $STATE
    for pair in tuiui-a:0.2.19 tuiui-b:0.3.3; do
        U=${pair%%:*} OLD=${pair##*:}
        echo "== $U: update from $OLD"
        useradd -m -s /bin/bash $U
        loginctl enable-linger $U
        within 20 as "systemctl --user show -p Version" || bad "$U: no systemd for this user"
        install -d -o $U -g $U /home/$U/.local /home/$U/.local/bin
        # A program that says who it is and stays.
        printf '#!/bin/sh\necho $$ > "$HOME/$1.pid"\nexec sleep 1000000\n' > /home/$U/stay
        chmod 755 /home/$U/stay

        tar -xzf old-$OLD.tar.gz -C /home/$U/.local/bin
        chown -R $U:$U /home/$U/.local
        is "$U: old version" "$(as "tuiui --version" | grep -o "$OLD" | head -n 1)" $OLD
        yes_ "$U: old version installs its service" as "tuiui service install"
        within 15 as "systemctl --user is-active $APP"
        is "$U: $APP" "$(as "systemctl --user is-active $APP")" active
        as "[ -e .config/systemd/user/$SEATS ]" && had=yes || had=no
        is "$U: $OLD has a unit for the seats" $had "$([ $OLD = 0.2.19 ] && echo no || echo yes)"
        yes_ "$U: old version starts" as "tuiui start"
        yes_ "$U: an app starts" as "tuiui launch /home/$U/stay app"
        within 10 test -s /home/$U/app.pid
        pid=$(app_pid app); host=$(prop $APP MainPID)
        if running "$pid"; then ok "$U: the app runs ($pid)"; else bad "$U: the app does not run"; fi
        : > /home/$U/tuiui-debug.log

        # The way install.sh does it, then what the notes tell people to do.
        tar -xzf new.tar.gz -C /home/$U/.local/bin
        chown $U:$U /home/$U/.local/bin/tuiui
        yes_ "$U: tuiui reload" as "tuiui reload"
        within 40 grep -aq 'service: `systemctl --user daemon-reload` ok' /home/$U/tuiui-debug.log
        said=$(grep -ao 'service: `systemctl --user [a-z-]*[^`]*` [a-z]*' /home/$U/tuiui-debug.log | sed 's/.*--user //' | tr -d '`' | paste -sd, -)
        if [ $had = no ]; then want="enable $SEATS ok,daemon-reload ok"; else want="daemon-reload ok"; fi
        is "$U: what the update asked systemd" "$said" "$want"
        units "after reload"
        is "$U: the same app server" "$(prop $APP MainPID)" "$host"
        if running "$pid"; then ok "$U: the app still runs"; else bad "$U: the update ended the app"; fi

        yes_ "$U: a seat is saved" as "tuiui seat add keep -- /home/$U/stay seat"
        yes_ "$U: the app server restarts" as "systemctl --user restart $APP"
        within 15 as "systemctl --user is-active $APP"
        units "after restart"
        new=$(prop $APP MainPID)
        if [ "$new" != "$host" ] && running "$new"; then ok "$U: a new app server ($new)"; else bad "$U: no new app server ($host, $new)"; fi
        is "$U: it runs the new program" "$(readlink "/proc/$new/exe")" "/home/$U/.local/bin/tuiui"
        running "$pid" && bad "$U: the old app outlived its server" || ok "$U: the restart ended the old app"
        # It may have run already (then a plain start does nothing); tuiui also uses restart.
        yes_ "$U: $SEATS runs again" as "systemctl --user restart $SEATS"
        within 15 test -s /home/$U/seat.pid
        if running "$(app_pid seat)"; then ok "$U: the seat runs"; else bad "$U: the seat does not run"; fi
    done
    booted > $STATE/boot
    echo $fails > $STATE/fails
    [ $fails = 0 ] && echo "Now reboot this container and run the same command again."
    finish "before the reboot"
fi

[ -s $STATE/boot ] || die "the first part did not end; use a new container"
[ "$(cat $STATE/boot)" != "$(booted)" ] || die "reboot the container first"
is "steps that failed before the reboot" "$(cat $STATE/fails)" 0
for U in tuiui-a tuiui-b; do
    echo "== $U: after the reboot, nobody logged in"
    old=$(stat -c %Y $STATE/boot)
    within 60 test /home/$U/seat.pid -nt $STATE/boot
    units "after reboot"
    is "$U: $SEATS" "$(as "systemctl --user is-active $SEATS")" active
    if [ "$(stat -c %Y /home/$U/seat.pid)" -gt "$old" ] && running "$(app_pid seat)"; then ok "$U: the seat came back by itself"; else bad "$U: the seat did not come back"; fi
    is "$U: failed units" "$(as "systemctl --user --failed --no-legend --plain" | awk '{print $1}' | paste -sd' ' -)" ""
    yes_ "$U: the new version installs its service again" as "tuiui service install"
    units "after install"
done
finish "after the reboot"
