#!/usr/bin/env python3
"""Save the messages sessions got since a time, and send them again. (authored by agents)

For going back after a switch: the old database lacks what came after it.
  resend_messages.py save DB SINCE_EPOCH OUT.json   people's messages first, then agents', each in order
  resend_messages.py send OUT.json URL              6 s apart, so runners do not all start at once
Check and trim OUT.json in between. `send` marks each entry it delivered, so it can be run again.
"""

import json
import os
import re
import sqlite3
import sys
import time
import urllib.request

NOTE = "(Sent again: Omnigent went back to its old version and lost this message. If you already acted on it, do not repeat it.)"
# Texts that programs make again by themselves.
AUTOMATIC = (
    "<task-notification", "<system-reminder", "[SYSTEM NOTIFICATION", "<command-", "<local-command", "/compact",
    "This session is being continued", "Continue your ready items", "Time to reorder the human's threads",
    "These items you gave the human", "The human's items changed", "Handle these agent problems", "amh sent the text you ended", "amh quota:",
)  # fmt: skip
FROM_AGENTS = re.compile(
    r"<agent_message|All dependencies resolved|The date these items waited|Configured email route|Your task's block"
    r"|The agent of |Task tag: |[\w-]+\.md(#\d+: \w+| offers you) "
)


def save(db: str, since: str, out: str) -> None:
    rows = sqlite3.connect(
        f"file:{db}?mode=ro", uri=True
    ).execute(
        "select lower(hex(i.conversation_id)), i.created_at, i.data from conversation_items i"
        " join conversations c on c.id = i.conversation_id and c.workspace_id = i.workspace_id"
        " where i.type = 1 and i.created_at >= ? and c.parent_conversation_id is null"  # not subagents
        " order by i.created_at, i.position",
        (int(since),),
    )
    found, seen = [], set()
    for session, at, data in rows:
        item = json.loads(data)
        text = "".join(
            part.get("text", "") for part in item.get("content", []) if isinstance(part, dict)
        )
        body = text.strip()
        inner = (
            body.split("\n", 1)[1].strip()
            if body.startswith("<pasted_content") and "\n" in body
            else body
        )
        if (
            item.get("role") != "user"
            or not body
            or inner.startswith(AUTOMATIC)
            or (session, body) in seen
        ):
            continue
        seen.add((session, body))
        agent = bool(FROM_AGENTS.match(inner))  # whatever is not recognized counts as a person's
        found.append(
            {
                "from": "agent" if agent else "person",
                "session": session,
                "at": at,
                "text": text,
                "sent": False,
            }
        )
    found.sort(key=lambda entry: entry["from"] == "agent")
    write(out, found)
    print(
        f"{sum(e['from'] == 'person' for e in found)} from people, {len(found)} in all, in {out}"
    )


def write(path: str, entries: list[dict]) -> None:
    with open(os.open(path + ".part", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as file:
        json.dump(entries, file, ensure_ascii=False, indent=1)
    os.replace(path + ".part", path)


def send(path: str, url: str) -> None:
    with open(path) as file:
        entries = json.load(file)
    waiting = [entry for entry in entries if not entry["sent"]]
    for n, entry in enumerate(waiting):
        time.sleep(6 if n else 0)
        content = [{"type": "input_text", "text": f"{entry['text']}\n\n{NOTE}"}]
        body = {"type": "message", "data": {"role": "user", "content": content}}
        request = urllib.request.Request(
            f"{url}/v1/sessions/{entry['session']}/events",
            data=json.dumps(body).encode(),
            headers={"content-type": "application/json"},
        )
        try:
            urllib.request.urlopen(request, timeout=30).close()
        except OSError as error:  # e.g. a session created after the switch
            print(f"NOT SENT to {entry['session']}: {error}")
            continue
        entry["sent"] = True
        write(path, entries)
    print(f"{sum(entry['sent'] for entry in entries)} of {len(entries)} sent")


if __name__ == "__main__":
    if len(sys.argv) == 5 and sys.argv[1] == "save":
        save(*sys.argv[2:])
    elif len(sys.argv) == 4 and sys.argv[1] == "send":
        send(*sys.argv[2:])
    else:
        sys.exit(__doc__)
