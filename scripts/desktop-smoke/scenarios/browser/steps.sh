# The built-in browser opens a page of the workspace and reads it. Needs a
# Chrome: CHATTY_CHROME, or one that is installed. The smoke profile launches
# it without Chrome's own sandbox, which a container or a CI runner may not
# allow; nothing but the workspace page is opened.
if [[ -z "${CHATTY_CHROME:-}" ]] && ! command -v google-chrome chromium chromium-browser >/dev/null 2>&1; then
  echo "no Chrome: set CHATTY_CHROME or install one" >&2
  exit 1
fi
pause 1
say "Open the page in the workspace and tell me what it says"
wait_reply 120 1.5
