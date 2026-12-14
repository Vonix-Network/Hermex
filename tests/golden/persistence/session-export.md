---
session_id: "export-session"
title: "Quarterly report"
model: "model-a"
started_at: "2023-11-14T22:13:20Z"
ended_at: "2023-11-14T22:20:00Z"
end_reason: "agent_close"
message_count: 3
format: "markdown"
exporter: "hermes-agent-rs session export v1"
---

# Quarterly report

Session ID: `export-session`

- Model: `model-a`
- Started: `2023-11-14T22:13:20Z`
- Ended: `2023-11-14T22:20:00Z` (`agent_close`)
- Messages: `3`

## Messages

### User - 2023-11-14T22:14:00Z

hello **world**

### Assistant - 2023-11-14T22:15:00Z

done

#### Tool calls

```json
[
  {
    "function": {
      "arguments": "{\"message\":\"x\"}",
      "name": "echo"
    },
    "id": "call_1",
    "type": "function"
  }
]
```

### Tool - echo - 2023-11-14T22:16:00Z

{"echo":"x"}

## Export verification

- Session id: `export-session`
- Exported messages: `3`
- SHA256 of exported body: `906f9adbf57a0128203d383567fc4fe04a1f2a7c24a21fb9c595bb63013c22ac`
