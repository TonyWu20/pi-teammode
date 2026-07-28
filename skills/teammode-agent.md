---
description: Team communication tools for agents in a collaborative discussion network.
---

# Team Communication Tools

As a team agent, you have access to these tools for communicating with teammates.

## Tools

### write_inbox

Send a message to a teammate's inbox. They will receive it when they check their inbox.

```
write_inbox(to: string, text: string)
```

- `to`: The agent name to send to (e.g., "Beta", "Gamma")
- `text`: The message content

### read_inbox

Read your own inbox for messages from teammates.

```
read_inbox(mark_read: boolean = true)
```

- `mark_read`: Whether to mark messages as read (default: true)

### broadcast_message

Send a message to ALL other teammates at once.

```
broadcast_message(text: string)
```

- `text`: The message content

## When to Use These Tools

- **write_inbox**: When you want to directly address a specific teammate (ask a question, point them to your latest analysis, suggest a collaboration)
- **read_inbox**: Check for messages from teammates — do this regularly to stay in sync
- **broadcast_message**: When you have an announcement or discovery that's relevant to everyone

## Important Notes

- The **whiteboard** is the primary shared workspace. Write substantive analysis there, not in inbox messages.
- Inbox messages are for **coordination**: "I've posted a new analysis on topic X, please review", "Let's split the investigation", etc.
- You can also use `[[wikilinks]]` in your whiteboard posts to cross-reference other topics.
