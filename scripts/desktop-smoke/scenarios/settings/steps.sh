# The Settings window opens, and the app still answers afterwards.
pause 1
press ctrl+comma
for _ in $(seq 1 40); do
  xdotool search --onlyvisible --name 'Settings' >/dev/null 2>&1 && break
  sleep 0.25
done
xdotool search --onlyvisible --name 'Settings' >/dev/null 2>&1 || { echo "no Settings window" >&2; exit 1; }
screenshot settings
pause 1
xdotool windowactivate "$WIN"
pause 0.5
say "Are you still there?"
wait_reply 60 1.5
