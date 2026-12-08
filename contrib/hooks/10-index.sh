#!/bin/sh
# Example hook: append each finished recording to a CSV index next to the recordings.
# Install: cp contrib/hooks/10-index.sh ~/.config/callrec/hooks.d/ && chmod +x it.
index="$(dirname "$CALLREC_FILE")/index.csv"
[ -f "$index" ] || echo "started_at,ended_at,duration_secs,app,title,file" > "$index"
printf '%s,%s,%s,%s,"%s",%s\n' "$CALLREC_STARTED_AT" "$CALLREC_ENDED_AT" "$CALLREC_DURATION_SECS" \
  "$CALLREC_APP" "$(printf %s "$CALLREC_TITLE" | sed 's/"/""/g')" "$CALLREC_FILE" >> "$index"
