#!/bin/bash
# Opens the login screen of a built gravecord, drawn by lavapipe, with no network, and keeps pictures of it:
#   login-screens.sh <program> <folder for the pictures> <name of the pictures> <mode>...
# The modes: x11 (Xvfb), weston (Wayland, Weston in Xvfb) and sway (Wayland, without a screen; Arch's Weston has no X11
# backend).
# Not as root. Fails when the window does not open, the program ends, or the picture stays empty.
set -euo pipefail

if [ "$1" != --inside ]; then
  for mode in "${@:4}"; do
    work=$(mktemp -d)
    if ! timeout -k 5s 180s xvfb-run -a -s '-screen 0 1280x720x24 -nolisten tcp' \
      dbus-run-session -- bash "$0" --inside "$mode" "$work" "$@" > "$work/log" 2>&1; then
      tail -n 20 "$work/log"
      for log in app compositor; do [ ! -f "$work/$log.log" ] || grep -vE '^\[ *[0-9]+\.[0-9]+\]' "$work/$log.log" | tail -n 30; done
      echo "the login screen did not open on $mode"
      exit 1
    fi
    grep -F "$mode: " "$work/log"
  done
  exit
fi

mode=$2 work=$3 program=$4 picture=$5/$6-$2.png
umask 077
mkdir "$work"/{home,runtime,tmp}
export HOME=$work/home XDG_RUNTIME_DIR=$work/runtime TMPDIR=$work/tmp GRAVECORD_PROFILE=login-screens
unset XDG_CONFIG_HOME XDG_CACHE_HOME XDG_DATA_HOME XDG_STATE_HOME WAYLAND_DISPLAY
# Nothing answers on that port.
export HTTPS_PROXY=http://127.0.0.1:9 HTTP_PROXY=http://127.0.0.1:9 ALL_PROXY=http://127.0.0.1:9
VK_DRIVER_FILES=$(ls /usr/share/vulkan/icd.d/lvp_icd*.json | head -n 1)
export VK_DRIVER_FILES LIBGL_ALWAYS_SOFTWARE=1
# The AppImage carries no software driver: its loader takes the system's with this.
export SHARUN_ALLOW_SYS_VKICD=1 APPIMAGE_EXTRACT_AND_RUN=1

started=()
trap 'kill "${started[@]}" 2>/dev/null || true; wait' EXIT
# Tries a command every half second, for a minute, while the programs started here run.
until_true() {
  local try pid
  for try in $(seq 120); do
    for pid in "${started[@]}"; do kill -0 "$pid" || { echo "a program ended"; exit 1; }; done
    ! "$@" || return 0
    sleep 0.5
  done
  echo "waited too long for: $*"
  exit 1
}
shoot() { if [ "$mode" = sway ]; then grim "$picture"; else import -window root "$picture"; fi; }
colors() { shoot && identify -format '%k' "$picture"; }
window() { xwininfo -root -tree | grep -q '"gravecord".*1280x720'; }
frames() { [ "$(grep -cE 'wl_surface.*[.]attach\(wl_buffer' "$work/app.log")" -ge 2 ]; }
drawn() { [ "$(colors)" -gt 240 ]; }

if [ "$mode" = x11 ]; then
  XDG_SESSION_TYPE=x11 "$program" > "$work/app.log" 2>&1 &
  started+=($!)
  until_true window
else
  if [ "$mode" = weston ]; then
    weston --backend=x11 --width=1280 --height=720 --no-config --idle-time=0 --renderer=pixman \
      > "$work/compositor.log" 2>&1 &
  else
    echo 'output HEADLESS-1 mode 1280x720' > "$work/sway.conf"
    WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman sway --config "$work/sway.conf" \
      > "$work/compositor.log" 2>&1 &
  fi
  started+=($!)
  socket() { WAYLAND_DISPLAY=$(cd "$XDG_RUNTIME_DIR" && ls | grep -xE 'wayland-[0-9]+'); }
  until_true socket
  export WAYLAND_DISPLAY
  # Without an X server to fall back to.
  env -u DISPLAY XDG_SESSION_TYPE=wayland WAYLAND_DEBUG=client "$program" > "$work/app.log" 2>&1 &
  started+=($!)
  until_true frames
fi
until_true drawn
# It still runs a moment later, and the picture shows the finished screen.
sleep 3
until_true drawn
echo "$mode: $(identify -format '%wx%h, %k colors' "$picture")"
