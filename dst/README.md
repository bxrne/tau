# dstest — Chaos Testing for Tau Containers

This directory contains **dstest** scripts for testing Tau's container resilience under fault injection. dstest is a deterministic chaos testing framework that injects faults into Docker containers and verifies system behavior.

## What is dstest?

dstest runs Lua scripts that:
- Spin up containerized services
- Inject faults (pause, kill, resource deprivation)
- Make HTTP requests to verify health
- Assert expected behavior under chaos

Same seed = identical fault sequence, making failures reproducible and debuggable.

## Installing

```bash
# From crates.io
cargo install dstest

# From source
cargo install --git https://github.com/bxrne/dstest dstest
```

## Running

```bash
# Run a script
dstest < dst/alive.lua

# Or via stdin
cat dst/alive.lua | dstest

# From repo root during development
cat dst/alive.lua | cargo run --release --bin dstest
```

## Scripts

| File | Purpose |
|------|---------|
| `core.lua` | Shared module: spawn, health/metrics assertions, TCP helpers, protocol expectations, coroutine-based orchestrator |
| `alive.lua` | Health + metrics check with single fault injection |
| `smoke.lua` | Full protocol smoke test: AUTH, CREATE, APPEND, DERIVE, point lookups, SHOW LENSES, out-of-range NIL, QUIT |
| `sweep.lua` | Table-driven multi-config orchestrator — spins up multiple containers with different env vars and runs fault rounds against all concurrently via coroutines |

## Architecture

`core.lua` is `require`d by every test script. It distills the shared setup (container spawn, key generation, health/metrics checks, TCP connect, protocol command helpers) into one module so test scripts stay declarative.

### Importing core

```lua
package.path = "dst/?.lua;" .. package.path
local core = require("core")
```

### Core API

```lua
local id = core.spawn()                        -- start a Tau container with defaults
local id = core.spawn({ env = { ... } })        -- override spawn opts
core.assert_health(id)                         -- GET /healthz == 200
core.assert_metrics(id)                        -- GET /metrics == 200
local conn = core.connect(id)                   -- TCP to port 7070
local faults = core.faults_new()                -- fault counter
local ok = core.expect_ok(faults)              -- expects "OK" response
ok(conn, "AUTH admin changeme_use_a_strong_password")
core.assert_zero_faults(faults)                -- asserts 0 faults at end
core.step_and_check(id)                         -- inject fault + health check
core.cleanup(id)                                -- clear faults, log done
```

### Orchestrator

`core.orchestrate(specs, opts)` runs multiple experiments concurrently using Lua coroutines. One shared fault campaign is injected across all containers; each coroutine's `check` function verifies health after each fault round.

```lua
local report = core.orchestrate({
    {
        name = "baseline",
        spawn_opts = nil,
        setup = function(id, M) M.connect(id) end,
        check = function(id, fault, M)
            if fault.fault ~= "pause" and fault.fault ~= "kill" then
                local r = dstest.http(id, "GET", "/healthz")
                assert(r.status == 200)
            end
        end,
    },
}, { rounds = 10 })
```

Each spec field:

| Field | Required | Description |
|-------|----------|-------------|
| `name` | yes | Label for results output |
| `spawn_opts` | no | Override table passed to `core.spawn` |
| `spawn` | no | Custom spawn function (replaces `spawn_opts`) |
| `setup` | no | Called once with `(id, M)` before fault rounds |
| `check` | no | Called each round with `(id, fault_result, M)` |
| `teardown` | no | Called with `(id, M)` after all rounds (defaults to `dstest.clear`) |

Returns `{ passed, failed, total, results }`.

## Fault Types

| Fault | Effect |
|-------|--------|
| `pause` | Freeze container (cgroups) |
| `kill` | Kill container (SIGKILL) |
| `deprive:disk` | Throttle disk I/O to 1MB/s |
| `deprive:network` | Disconnect from bridge network |
| `deprive:memory` | Halve memory limit (min 64MB) |
| `deprive:cpu` | Limit CPU to 20% quota |

## Configuration

Scripts configure weights for each fault type:

```lua
dstest.config({
    substrate = "docker",
    seed = 42,
    weights = {
        pause = 0.40,
        kill = 0.30,
        ["deprive:network"] = 0.20,
        ["deprive:memory"] = 0.10,
    },
})
```

## Determinism

The same seed produces identical fault sequences across runs:

```lua
dstest.config({ seed = 42 })
local r1 = dstest.run_steps(5)

dstest.config({ seed = 42 })
local r2 = dstest.run_steps(5)
-- r1 and r2 are identical
```

## Related

- dstest crate: linked via Cargo workspace
