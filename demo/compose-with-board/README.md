# Compose and Board side by side

This demo keeps the two manifests separate. Replace the SSH targets, tool paths,
working directories, principals, connection URL, and profile names before use.

- `herdr-compose.yml` is read by `herdr-compose`. It only manages ordinary services.
- `herdr-board.yml` is read by `herdr-board`. It describes the collaboration scope and
  the agents that may use it.
- `connections.example.yml` shows the machine-local connection aliases. Copy it to
  `$XDG_CONFIG_HOME/herdr-board/connections.yml` (or pass `--connections`). Every machine
  keeps its own copy and its own token source; tokens are never copied between machines.

```sh
# Services and hosts (unchanged Compose contract)
herdr-compose -f demo/compose-with-board/herdr-compose.yml up

# Prepare terminals/descriptors; this does not start polling
herdr-board -f demo/compose-with-board/herdr-board.yml --agent scout up

# In each real terminal, the agent checks who it is and pulls on its own
herdr-board -f demo/compose-with-board/herdr-board.yml --agent scout whoami --json
herdr-board -f demo/compose-with-board/herdr-board.yml --agent scout doctor --json
herdr-board -f demo/compose-with-board/herdr-board.yml --agent scout next --json
```

No Board message, task, or reminder is ever typed into a terminal. An agent that is
sitting at its prompt stays quiet until it runs `next` itself.
