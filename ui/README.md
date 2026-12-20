# Qulen UI (On-Demand Minimal Frontend)

This directory holds the minimal HTML/CSS/TypeScript UI embedded directly into `qulen-ui-shell` in Milestone 3:
- Spawned strictly on demand when the user opens the Library, Player, or Settings window.
- Terminated completely on window close so `qulen-daemon` stays at 0.00% CPU and <10 MB RAM.
- Communicates only with `127.0.0.1` over HTTP Range + WebSocket using a random per-run auth token.
