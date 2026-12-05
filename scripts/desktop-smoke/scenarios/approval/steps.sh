# A shell command waits for the user's OK; Alt+Y gives it, and only then
# does the command run.
pause 1
say "Write the marker file with a shell command"
wait_request 1 60          # the app sent the message; the scripted reply asks for the tool
pause 3                     # the approval is pending now
[[ ! -e "$RUN_DIR/workspace/approved.txt" ]] || { echo "the command ran before it was approved" >&2; exit 1; }
press alt+y
wait_reply 60 1.5
