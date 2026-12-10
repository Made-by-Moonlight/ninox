---
name: message-topic
description: name a cross-orchestrator conversation with `ninox send --topic` so the Swarm view shows what it is about.
---

# Name the conversation

When you message a session in another orchestrator's tree (another
orchestrator, or one of its workers), give the thread a short subject on the
first message:

```bash
ninox send <session-id> "<message>" --topic "queue rollout"
```

The Swarm view shows the topic next to the thread count. Without one it shows
your latest message instead. The topic belongs to the pair of orchestrators,
and the last one set wins, so pass `--topic` again only when the subject
changes. Keep it to a few words; it is plain text.

`--topic` does nothing for messages inside your own tree.
