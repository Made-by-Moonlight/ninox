---
name: message-topic
description: name a conversation with another orchestrator's tree using `ninox send --topic` so the Swarm view shows what it is about.
---

# Name the conversation

If you message a session outside your own orchestrator's tree, give the
thread a short subject on the first message:

```bash
ninox send <session-id> "<message>" --topic "queue rollout"
```

The Swarm view shows the topic next to the thread count; without one it shows
your latest message. The last topic set for the pair of orchestrators wins, so
pass it again only when the subject changes. Keep it to a few words; it is
plain text. `--topic` does nothing for messages to your own orchestrator or
its other workers.
