# The leader hands a task to a local worker (a chatty-tui process the app
# starts through its broker) and gets the worker's answer back. Two text
# replies end it: the worker's, then the leader's.
pause 1
say "Have a worker do this"
wait_reply 180 0.2
(( $(grep -c "turn complete" "$MOCK_LOG") >= 2 )) || wait_reply 180 0.2
pause 1.5
