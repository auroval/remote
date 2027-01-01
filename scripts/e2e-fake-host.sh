#!/usr/bin/env bash
# End-to-end check of the Linux client against the fake host: pairing (right
# and wrong code), video decode and display (SDL offscreen), an unpaired
# client refused by the host, a host with a different certificate refused
# by the client, and the host's sound reaching the player.
# Runs inside the devcontainer image; expects built debug binaries.
set -euo pipefail
B=${CARGO_TARGET_DIR:-target}/debug
export SDL_VIDEO_DRIVER=offscreen
# No sound card here: SDL's dummy output plays in real time into nothing.
export SDL_AUDIO_DRIVER=dummy
log=${E2E_LOG:-$(mktemp -d)}
fail() { echo "FAIL: $*"; for f in "$log"/*.log; do echo "--- $f"; cat "$f"; done; exit 1; }
# Never leave a fake host running, whatever happens.
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
# Each client gets its own config directory: its own identity and hosts.
client() { local who=$1; shift; XDG_CONFIG_HOME="$log/$who" timeout 20 "$B/auroval" "$@"; }

"$B/examples/fake_host" --port 4511 --pair-code 123456 --frames 150 >"$log/host.log" 2>&1 &
host1=$!
sleep 1

# A wrong code is refused.
if client a pair 127.0.0.1:4511 --code 000000 2>"$log/wrong-code.log"; then
  fail "pairing with a wrong code succeeded"
fi
grep -q "wrong code" "$log/wrong-code.log" || fail "no 'wrong code' message"

# The right code pairs, under the name we give.
client a pair 127.0.0.1:4511 --code 123-456 --name fake >"$log/pair.log" 2>&1 || fail "pairing failed"
client a hosts | grep -q "fake" || fail "paired host not listed"

# Another client, pinned to the same host but never paired: the host says no.
mkdir -p "$log/b/auroval"
cp "$log/a/auroval/hosts" "$log/b/auroval/hosts"
if client b fake 2>"$log/unpaired.log"; then
  fail "an unpaired client was let in"
fi
grep -q "doesn't know this client" "$log/unpaired.log" || fail "no 'not paired' message"

# The paired client gets video.
client a fake | tee "$log/client.log"
wait $host1
shown=$(grep -c "fps shown" "$log/client.log" || true)
[ "$shown" -ge 3 ] || fail "expected at least 3 seconds of video, got $shown"
grep -q "connected: .*, H.264 4:2:0" "$log/client.log" || fail "the client didn't report the agreed video format"

# HEVC 4:2:0 and 4:4:4: a client that offers it (forced here; normally only
# with a GPU to decode on) gets it from a host that can send it, and shows
# it (4:4:4 turned into BGRA).
port=4517
for codec in hevc hevc444; do
  "$B/examples/fake_host" --port $port --pair-code 777888 --frames 150 >"$log/host-$codec.log" 2>&1 &
  hosted=$!
  sleep 1
  client "g$codec" pair 127.0.0.1:$port --code 777888 --name "$codec" >"$log/pair-$codec.log" 2>&1 || fail "pairing for $codec failed"
  AUROVAL_CODECS=$codec,h264 client "g$codec" "$codec" >"$log/$codec.log" 2>&1 || true
  wait $hosted || true
  want=$([ $codec = hevc ] && echo "HEVC 4:2:0" || echo "HEVC 4:4:4")
  grep -q "connected: .*, $want" "$log/$codec.log" || fail "no $want session: $(grep connected "$log/$codec.log")"
  n=$(grep -c "fps shown" "$log/$codec.log" || true)
  [ "$n" -ge 3 ] || fail "expected at least 3 seconds of $want video, got $n: $(grep -v 'fps shown' "$log/$codec.log" | tail -3)"
  port=$((port + 1))
done
hevc_shown=$(grep -c "fps shown" "$log/hevc.log" || true)
hevc444_shown=$(grep -c "fps shown" "$log/hevc444.log" || true)

# Something else on the paired host's address (a new identity): the client says no.
"$B/examples/fake_host" --port 4512 --frames 30 >"$log/host2.log" 2>&1 &
host2=$!
sleep 1
sed 's/127.0.0.1:4511 fake/127.0.0.1:4512 imposter/' "$log/a/auroval/hosts" >"$log/a/auroval/hosts.new"
mv "$log/a/auroval/hosts.new" "$log/a/auroval/hosts"
if client a imposter 2>"$log/imposter.log"; then
  fail "the client accepted a host with a different certificate"
fi
kill $host2 2>/dev/null || true
grep -q "different certificate" "$log/imposter.log" || fail "no 'different certificate' message"

# The host goes away mid-session ("shutting down") and comes back with the
# same identity: the client reconnects by itself and gets video again.
state="$log/host-state"; mkdir -p "$state"
"$B/examples/fake_host" --port 4513 --state "$state" --pair-code 654321 >"$log/host3.log" 2>&1 &
host3=$!
sleep 1
client c pair 127.0.0.1:4513 --code 654321 --name restarting >"$log/pair3.log" 2>&1 || fail "pairing with host 3 failed"
kill $host3; wait $host3 2>/dev/null || true
"$B/examples/fake_host" --port 4513 --state "$state" --frames 60 --close-code 4 >"$log/host3a.log" 2>&1 &
host3a=$!
sleep 1
client c restarting >"$log/reconnect.log" 2>&1 &
reconnecting=$!
wait $host3a || true # 60 frames, then "shutting down"
"$B/examples/fake_host" --port 4513 --state "$state" --frames 90 >"$log/host3b.log" 2>&1 &
host3b=$!
wait $reconnecting || true
wait $host3b || true
grep -q "connection lost: the Mac host is shutting down" "$log/reconnect.log" || fail "no 'connection lost' after the host shut down"
grep -q "^reconnected" "$log/reconnect.log" || fail "the client didn't reconnect"
grep -q "disconnected" "$log/host3b.log" || fail "no session with the restarted host"

# A short network outage (3 s, nothing from the host gets through): the
# client waits it out on the same connection and the picture is back within
# a second. A long one (15 s, both ways): the client gives up on the
# connection, tells the host it lost the link, and reconnects by itself
# once the network is back.
"$B/examples/fake_host" --port 4522 --pair-code 222333 --frames 240 --outage 2:3 >"$log/host-outage.log" 2>&1 &
outage_host=$!
sleep 1
client l pair 127.0.0.1:4522 --code 222333 --name outage >"$log/pair-outage.log" 2>&1 || fail "pairing with the outage host failed"
client l outage >"$log/outage.log" 2>&1 || true
wait $outage_host || true
grep -q "^no answer from the Mac" "$log/outage.log" || fail "the client didn't notice the outage: $(tail -3 "$log/outage.log")"
grep -q "connection lost" "$log/outage.log" && fail "a 3 s outage cost the connection: $(grep 'connection lost' "$log/outage.log")"
back=$(sed -n 's/^the Mac answers again after \([0-9.]*\) s, same connection$/\1/p' "$log/outage.log")
[ -n "$back" ] || fail "the picture didn't come back on the same connection: $(tail -3 "$log/outage.log")"
awk -v b="$back" 'BEGIN { exit !(b < 4.0) }' || fail "the picture took ${back} s to come back after a 3 s outage"
grep -q "client asked for a keyframe" "$log/host-outage.log" || fail "no keyframe asked for after the outage"
"$B/examples/fake_host" --port 4523 --pair-code 444555 --outage 2:15:both --mic >"$log/host-long.log" 2>&1 &
long_host=$!
sleep 1
client m pair 127.0.0.1:4523 --code 444555 --name long >"$log/pair-long.log" 2>&1 || fail "pairing with the long-outage host failed"
XDG_CONFIG_HOME="$log/m" timeout 24 "$B/auroval" long >"$log/long.log" 2>&1 || true
kill $long_host 2>/dev/null || true; wait $long_host 2>/dev/null || true
grep -q "connection lost: no answer from the Mac for 12 s" "$log/long.log" || fail "the client didn't give up on the dead connection: $(tail -3 "$log/long.log")"
grep -q "^reconnected" "$log/long.log" || fail "the client didn't reconnect after the outage: $(tail -3 "$log/long.log")"
[ "$(grep -c '  video: ' "$log/host-long.log")" -ge 2 ] || fail "no second session after the outage"
# The microphone: on in both sessions, and what was said while disconnected
# isn't sent afterwards (100 packets a second is live).
most=$(awk '/^  video: /{s++} /^  mic: /{n[s]++; if ($2 > m) m = $2} END {print (n[1] && n[2]) ? m : "none"}' "$log/host-long.log")
[ "$most" != none ] || fail "no microphone in one of the sessions: $(grep mic "$log/host-long.log")"
[ "$most" -le 160 ] || fail "$most microphone packets in one second: old speech was sent after the outage"

# Files from the Mac: a copy the host sends lands, whole, in the client's
# cache folder (for the clipboard), and the folder is gone after the session.
mkdir -p "$log/copy/folder/sub"
head -c 3000000 /dev/urandom >"$log/copy/folder/big.bin"
echo small >"$log/copy/folder/sub/small.txt"
"$B/examples/fake_host" --port 4524 --pair-code 242424 --frames 150 --send-files "$log/copy/folder" >"$log/host-files.log" 2>&1 &
files_host=$!
sleep 1
client n pair 127.0.0.1:4524 --code 242424 --name files >"$log/pair-files.log" 2>&1 || fail "pairing with the files host failed"
XDG_CACHE_HOME="$log/n-cache" XDG_CONFIG_HOME="$log/n" timeout 20 "$B/auroval" files >"$log/files.log" 2>&1 &
files_client=$!
for _ in $(seq 40); do grep -q "from the Mac on the clipboard" "$log/files.log" && break; sleep 0.25; done
grep -q "from the Mac on the clipboard" "$log/files.log" || fail "the host's copy didn't arrive: $(grep files "$log/files.log")"
diff -r "$log/copy/folder" "$log"/n-cache/auroval-files/run-*/1/folder || fail "the host's copy arrived different"
wait $files_client || true
wait $files_host || true
[ -z "$(ls -A "$log/n-cache/auroval-files")" ] || fail "copies left behind after the session: $(ls -R "$log/n-cache/auroval-files")"

# Driving the window through the test hooks (a client built with
# --features test-hooks): Right Ctrl releases the grab and shows the LOCAL
# badge, a second one grabs again; a snapshot captures the window.
if grep -aq AUROVAL_TEST_SOCKET "$B/auroval"; then
  "$B/examples/fake_host" --port 4514 --pair-code 111222 --frames 900 >"$log/host4.log" 2>&1 &
  host4=$!
  sleep 1
  client d pair 127.0.0.1:4514 --code 111222 --name hooks >"$log/pair4.log" 2>&1 || fail "pairing with host 4 failed"
  sock="$log/hooks.sock"
  AUROVAL_TEST_SOCKET="$sock" XDG_CONFIG_HOME="$log/d" timeout 20 "$B/auroval" hooks >"$log/hooks-client.log" 2>&1 &
  hooked=$!
  hook() { scripts/hook.py "$sock" "$@"; }
  hook state | grep -q '"grabbed":true' || fail "not grabbed at the start: $(hook state)"
  hook state | grep -q '"pointer":"local"' || fail "the host's pointer shape wasn't taken up: $(hook state)"
  # The window (640×360 offscreen) told the host its size; pictures now fit it.
  sleep 1
  hook state | grep -q '"picture":\[640,360\]' || fail "the picture didn't follow the window size: $(hook state)"
  grep -q "picture 640x360 (window 640x360)" "$log/host4.log" || fail "the host didn't resize: $(grep -i picture "$log/host4.log")"
  # The host's beep: a second's worth of packets by now, none lost.
  packets=$(hook state | sed -n 's/.*"audio":{"packets":\([0-9]*\),"lost":0,.*/\1/p')
  [ "${packets:-0}" -ge 50 ] || fail "no sound, or sound lost: $(hook state)"
  hook "key Right_Ctrl" >/dev/null
  hook state | grep -q '"grabbed":false' || fail "Right Ctrl didn't release: $(hook state)"
  hook state | grep -q '"tag":"LOCAL"' || fail "no LOCAL badge: $(hook state)"
  hook "snapshot $log/local.png" | grep -q '^ok ' || fail "snapshot failed"
  [ -s "$log/local.png" ] || fail "empty snapshot"
  hook "key Right_Ctrl" >/dev/null
  hook state | grep -q '"grabbed":true' || fail "Right Ctrl didn't grab again: $(hook state)"
  hook state | grep -q '"tag":"→ Mac"' || fail "no grab toast: $(hook state)"
  # The window grows mid-session: the picture follows (1280×720 into 1000×600).
  hook "resize 1000 600" >/dev/null
  sleep 1.5
  pw=$(hook state | sed -n 's/.*"picture":\[\([0-9]*\),.*/\1/p')
  [ "${pw:-0}" -ge 960 ] || fail "the picture didn't follow a resize: $(hook state)"
  [ "$(grep -c "  picture " "$log/host4.log")" -ge 2 ] || fail "the host didn't resize again: $(grep -i picture "$log/host4.log")"
  # Display match (#111): offered on the LOCAL badge, D switches. The fake
  # host then acts as a Mac in a mode of the window's size: the picture
  # fills the window instead of keeping 16:9. Remembered for this host.
  hook "resize 900 700" >/dev/null
  hook "key Right_Ctrl" >/dev/null
  hook state | grep -q '"key":"D","action":"Match the Mac to this window"' || fail "no display switch offered: $(hook state)"
  hook "key D" >/dev/null
  sleep 1
  grep -q "display: match" "$log/host4.log" || fail "the host wasn't asked for match: $(grep display "$log/host4.log")"
  hook state | grep -q '"window":\[900,700\],.*"picture":\[900,700\]' || fail "the picture didn't match the window: $(hook state)"
  hook state | grep -q '"action":"Show the whole display"' || fail "no way back to fit offered: $(hook state)"
  grep -q " match$" "$log/d/auroval/display" || fail "match wasn't remembered"
  hook "key Right_Ctrl" >/dev/null
  # Quitting must close the connection, not just go quiet: the Mac locks
  # right away only when the client says goodbye.
  kill -TERM $hooked
  wait $hooked || true
  wait $host4 || true
  grep -q "the client said goodbye" "$log/host4.log" || fail "the client quit without closing the connection: $(tail -3 "$log/host4.log")"

  # Clipboard: a copy here reaches the host once; the host's copy (it adds
  # " ✓") lands on our clipboard intact and doesn't bounce back; a copy over
  # the cap is skipped; --no-clipboard sends nothing; no content in the logs.
  "$B/examples/fake_host" --port 4516 --pair-code 555666 >"$log/host6.log" 2>&1 &
  host6=$!
  sleep 1
  client f pair 127.0.0.1:4516 --code 555666 --name clip >"$log/pair6.log" 2>&1 || fail "pairing with host 6 failed"
  sock6="$log/clip.sock"
  AUROVAL_TEST_SOCKET="$sock6" XDG_CONFIG_HOME="$log/f" timeout 20 "$B/auroval" clip >"$log/clip-client.log" 2>&1 &
  clipped=$!
  h6() { scripts/hook.py "$sock6" "$@"; }
  h6 state >/dev/null
  h6 'copy héllo 👋 wörld 世界\nline 2' >/dev/null
  sleep 1
  h6 paste | grep -qF '"héllo 👋 wörld 世界\u000aline 2 ✓"' || fail "the host's copy didn't arrive intact: $(h6 paste)"
  h6 "copybig 1100000" >/dev/null
  sleep 0.5
  [ "$(grep -c "clipboard: skipped a copy of 1100000 bytes" "$log/clip-client.log")" = 1 ] || fail "expected one skip line for a copy over the cap"
  kill -TERM $clipped; wait $clipped || true
  sent=$(grep -c "clipboard from client" "$log/host6.log" || true)
  [ "$sent" = 1 ] || fail "expected 1 copy at the host, got $sent (echo?)"
  AUROVAL_TEST_SOCKET="$sock6" XDG_CONFIG_HOME="$log/f" timeout 20 "$B/auroval" clip --no-clipboard >"$log/noclip-client.log" 2>&1 &
  clipped=$!
  h6 state >/dev/null
  h6 'copy not for the Mac' >/dev/null
  sleep 1
  kill -TERM $clipped; wait $clipped || true
  kill $host6 2>/dev/null || true; wait $host6 2>/dev/null || true
  grep -q "clipboard sync off" "$log/host6.log" || fail "--no-clipboard didn't tell the host"
  sent=$(grep -c "clipboard from client" "$log/host6.log" || true)
  [ "$sent" = 1 ] || fail "--no-clipboard still sent a copy"
  if grep -q -E "héllo|not for the Mac" "$log/host6.log" "$log/clip-client.log" "$log/noclip-client.log"; then
    fail "clipboard content in a log"
  fi

  # Another host key: --host-key wins over $AUROVAL_HOST_KEY; Right Ctrl
  # then reaches the Mac like any key, and the new key releases.
  "$B/examples/fake_host" --port 4521 --pair-code 212121 --frames 600 >"$log/host11.log" 2>&1 &
  host11=$!
  sleep 1
  client j pair 127.0.0.1:4521 --code 212121 --name keys >"$log/pair11.log" 2>&1 || fail "pairing with host 11 failed"
  sock11="$log/keys.sock"
  AUROVAL_HOST_KEY=Pause AUROVAL_TEST_SOCKET="$sock11" XDG_CONFIG_HOME="$log/j" timeout 20 "$B/auroval" keys --host-key ScrollLock >"$log/keys-client.log" 2>&1 &
  keyed=$!
  h11() { scripts/hook.py "$sock11" "$@"; }
  h11 state >/dev/null
  h11 "key Right_Ctrl" >/dev/null
  h11 state | grep -q '"grabbed":true' || fail "Right Ctrl still toggled with another host key: $(h11 state)"
  h11 "key ScrollLock" >/dev/null
  h11 state | grep -q '"grabbed":false' || fail "the host key didn't release: $(h11 state)"
  h11 state | grep -q '"key":"ScrollLock"' || fail "the badge doesn't name the host key: $(h11 state)"
  kill -TERM $keyed; wait $keyed || true
  kill $host11 2>/dev/null || true; wait $host11 2>/dev/null || true
  grep -q "input: Key { hid: 228" "$log/host11.log" || fail "Right Ctrl didn't reach the Mac"
  grep -q "input: Key { hid: 71" "$log/host11.log" && fail "the host key reached the Mac"

  # Login at the login window (#72): the host starts at the login window, so
  # the client shows the login form. Typing fills the account and password
  # (shown only as a length), Tab switches fields, and Enter sends them; the
  # host accepts and switches to the user session, so the form goes away.
  "$B/examples/fake_host" --port 4524 --pair-code 246802 --frames 900 --login-window >"$log/host-login.log" 2>&1 &
  login_host=$!
  sleep 1
  client p pair 127.0.0.1:4524 --code 246802 --name login >"$log/pair-login.log" 2>&1 || fail "pairing with the login host failed"
  sockp="$log/login.sock"
  AUROVAL_TEST_SOCKET="$sockp" XDG_CONFIG_HOME="$log/p" timeout 20 "$B/auroval" login >"$log/login-client.log" 2>&1 &
  logged=$!
  hp() { scripts/hook.py "$sockp" "$@"; }
  hp state >/dev/null
  hp state | grep -q '"login_window":true' || fail "the client didn't see the login window: $(hp state)"
  hp state | grep -q '"login":{"account":"","password_len":0,"focus":"account"' || fail "no login form at the login window: $(hp state)"
  # Type the account, Tab to the password, type it; the password shows only
  # as a length, never its text.
  hp "text pat" >/dev/null
  hp state | grep -q '"account":"pat"' || fail "the account field didn't fill: $(hp state)"
  hp "key Tab" >/dev/null
  hp state | grep -q '"focus":"password"' || fail "Tab didn't move to the password: $(hp state)"
  # A distinctive password, so a leak check can look for it; shown only as
  # its length.
  hp "text zqx" >/dev/null
  hp state | grep -q '"password_len":3' || fail "the password length didn't update: $(hp state)"
  hp state | grep -q "zqx" && fail "the password text showed in the window state"
  hp "snapshot $log/login.png" | grep -q '^ok ' || fail "login-form snapshot failed"
  hp "key Return" >/dev/null
  sleep 1
  hp state | grep -q '"login_window":false' || fail "the login didn't complete: $(hp state)"
  kill -TERM $logged; wait $logged || true
  kill $login_host 2>/dev/null || true; wait $login_host 2>/dev/null || true
  grep -q "login request: account 3 chars, password 3 chars" "$log/host-login.log" || fail "the host didn't get the credential request: $(grep -i login "$log/host-login.log")"
  # The password text must never appear in a log.
  if grep -q "zqx" "$log/login-client.log" "$log/host-login.log"; then fail "password text in a log"; fi
  # The account name is remembered for next time (never the password).
  grep -q "pat" "$log/p/auroval/login-accounts" || fail "the account name wasn't remembered"
  if grep -q "zqx" "$log/p/auroval/login-accounts"; then fail "the password was written to disk"; fi

  # A rejected account shows an error and keeps the form up for another try.
  "$B/examples/fake_host" --port 4525 --pair-code 135790 --frames 900 --login-window --login-reply refused >"$log/host-refuse.log" 2>&1 &
  refuse_host=$!
  sleep 1
  client q pair 127.0.0.1:4525 --code 135790 --name refuse >"$log/pair-refuse.log" 2>&1 || fail "pairing with the refuse host failed"
  sockq="$log/refuse.sock"
  AUROVAL_TEST_SOCKET="$sockq" XDG_CONFIG_HOME="$log/q" timeout 20 "$B/auroval" refuse >"$log/refuse-client.log" 2>&1 &
  refused=$!
  hq() { scripts/hook.py "$sockq" "$@"; }
  hq state >/dev/null
  hq "text bob" "key Tab" "text x" "key Return" >/dev/null
  sleep 1
  hq state | grep -q '"status":"error: ' || fail "a rejected login showed no error: $(hq state)"
  hq state | grep -q '"login_window":true' || fail "the form vanished after a rejected login: $(hq state)"
  kill -TERM $refused; wait $refused || true
  kill $refuse_host 2>/dev/null || true; wait $refuse_host 2>/dev/null || true

  hooks_ok=", window driven through the test hooks, clipboard both ways, another host key, login at the login window"
else
  hooks_ok=" (client built without test-hooks: window checks skipped)"
fi

# Any address: a paired Mac answering at an address the client doesn't know
# it by (as over a VPN) is recognised by its certificate; a stranger isn't.
"$B/examples/fake_host" --port 4519 --pair-code 919191 --frames 60 >"$log/host9.log" 2>&1 &
host9=$!
sleep 1
client i pair 127.0.0.1:4519 --code 919191 --name known >"$log/pair9.log" 2>&1 || fail "pairing with host 9 failed"
client i 127.0.0.2:4519 >"$log/any.log" 2>&1 || true
kill $host9 2>/dev/null || true; wait $host9 2>/dev/null || true
grep -q "127.0.0.2:4519 is known" "$log/any.log" || fail "the paired host wasn't recognised at another address: $(tail -3 "$log/any.log")"
grep -q "connected: " "$log/any.log" || fail "no session at the other address"
"$B/examples/fake_host" --port 4520 --frames 30 >"$log/host10.log" 2>&1 &
host10=$!
sleep 1
client i 127.0.0.2:4520 >"$log/stranger.log" 2>&1 || true
kill $host10 2>/dev/null || true; wait $host10 2>/dev/null || true
grep -q "isn't a Mac this client paired with" "$log/stranger.log" || fail "a stranger at an unknown address wasn't refused: $(tail -2 "$log/stranger.log")"

# Discovery: pair by the name a host announces on the LAN (mDNS), then
# connect after its remembered address went stale: the client finds it
# again by its certificate and remembers the new address.
lan_name="e2e fake $$"
"$B/examples/fake_host" --port 4515 --pair-code 333444 --frames 60 --announce "$lan_name" --state "$log/host5" >"$log/host5.log" 2>&1 &
host5=$!
sleep 1
client e pair "$lan_name" --code 333444 >"$log/pair5.log" 2>&1 || fail "pairing by LAN name failed"
grep -q "found $lan_name on the LAN" "$log/pair5.log" || fail "pairing didn't find the host on the LAN"
sed -i -E 's/^([0-9a-f]{64}) [^ ]+ /\1 192.0.2.1:4515 /' "$log/e/auroval/hosts"
client e >"$log/moved.log" 2>&1 || true
kill $host5 2>/dev/null || true; wait $host5 || true
grep -q "found .* on the LAN at .* (was 192.0.2.1:4515)" "$log/moved.log" || fail "the client didn't find the moved host"
grep -q "disconnected" "$log/host5.log" || fail "no session with the moved host"
if grep -q " 192.0.2.1:4515 " "$log/e/auroval/hosts"; then fail "the new address wasn't remembered"; fi

# A narrow path: packets of at most 1200 bytes, below QUIC's 1228 on the
# wire (as over a VPN on some mobile or guest networks). Pairing and a session
# still work, because the sockets allow fragmentation. Needs NET_ADMIN to set
# the loopback's MTU (CI has it); skipped without.
narrow_ok=""
old_mtu=$(cat /sys/class/net/lo/mtu)
if ip link set dev lo mtu 1200 2>/dev/null; then
  trap 'ip link set dev lo mtu "$old_mtu" 2>/dev/null || true; kill $(jobs -p) 2>/dev/null || true' EXIT
  "$B/examples/fake_host" --port 4570 --pair-code 343434 --frames 150 >"$log/host-narrow.log" 2>&1 &
  narrow_host=$!
  sleep 1
  client k pair 127.0.0.1:4570 --code 343434 --name narrow >"$log/pair-narrow.log" 2>&1 || fail "pairing over a 1200-byte path failed: $(tail -1 "$log/pair-narrow.log")"
  client k narrow >"$log/narrow.log" 2>&1 || true
  wait $narrow_host || true
  ip link set dev lo mtu "$old_mtu"
  n=$(grep -c "fps shown" "$log/narrow.log" || true)
  [ "$n" -ge 3 ] || fail "expected video over a 1200-byte path, got $n s: $(grep -v 'fps shown' "$log/narrow.log" | tail -2)"
  narrow_ok=", video over a 1200-byte path"
else
  narrow_ok=" (no NET_ADMIN: narrow-path check skipped)"
fi

echo "e2e OK: pairing (wrong code refused), $shown seconds of video (H.264), $hevc_shown (HEVC) and $hevc444_shown (HEVC 4:4:4), unpaired client and foreign host refused, reconnect after a host restart, outages ridden out (3 s) and reconnected after (15 s), a copy of files from the host received and cleaned up${hooks_ok}, found on the LAN by name and after moving, recognised at an unknown address${narrow_ok}"
