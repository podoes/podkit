# Verification

Checks that prove a property of a piece of code for every input, where tests only try some. Each row names what is proven, the harm if it is false, the command, and the code it covers. When a covered file changes, rerun the command; move the synced commit forward only after confirming the proof still describes the code.

| Check | Property | Harm if broken | Command | Covered code | Bounds and assumptions | Synced at |
|---|---|---|---|---|---|---|
| TLA+ `JobClaim` | No two running jobs share a lock key, a server runs at most `MAX_JOBS_PER_SERVER` non-exempt jobs, at most one canary deploy runs per server, and a job a live process runs is never marked failed. | Two deploys of one application at once; a server over its job limit; a live deploy reported as interrupted. | `scripts/tlc.sh JobClaim` | `crates/core/src/jobs/worker.rs`: `claim`, `claim_one`, `recover`, the final status update of `run_job` | 2 processes, 1 server, 3 jobs (2 deploys with different lock keys, 1 preview sharing a lock key), `MAX = 2`. No faults. A process is one incarnation: a restart is a new process. `run_after`, `claimed_by IS NULL` and job kinds other than deploy and preview are not modelled. | pending first merge |

`scripts/tlc.sh JobClaim JobClaimFaults` also loses the liveness connection of a process and changes a canary policy while a deploy runs. It is not a CI gate. It violates `NoLiveJobFailed` (#426) and `OneCanaryPerServer` (#427).

Read a TLC counterexample as a list of the code's steps, not as state dumps: each `State n: <Action>` names the function it mirrors in a comment of `verification/tla/JobClaim.tla`. A step no code path can take is a modelling error; fix the model.
