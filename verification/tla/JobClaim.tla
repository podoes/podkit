---------------------------- MODULE JobClaim ----------------------------
(***************************************************************************)
(* The job queue of crates/core/src/jobs/worker.rs at the granularity of   *)
(* its SQL statements: claiming a job, finishing one, and recovering the   *)
(* jobs of a process that is gone.                                         *)
(*                                                                         *)
(* A "process" is one incarnation of the server: a restart is a new        *)
(* process with a new instance id, so a crashed process never comes back.  *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Procs,          \* incarnations of the server over one database
    Servers,        \* servers jobs run on
    Jobs,           \* jobs, all queued at the start
    Kind,           \* Kind[j] in {"deploy", "preview"}; "preview" is exempt from the server cap
    LockKey,        \* LockKey[j]: jobs with one lock key never run together
    Server,         \* Server[j] in Servers
    App,            \* App[j]: the application a deploy belongs to (canary policy is per app)
    MAX,            \* MAX_JOBS_PER_SERVER
    ConnectionLoss, \* a process may lose the connection that holds its liveness lock
    CanaryToggles   \* an application's canary policy may change while its jobs run

VARIABLES
    status,     \* status[j] in {"queued", "running", "done", "failed"}
    claimedBy,  \* claimedBy[j]: the process that claimed j, or "none"
    phase,      \* phase[p]: "new", "locked", "read", "probed", "up", "dead"
    liveness,   \* liveness[p]: p holds pg_advisory_lock(instance), so others cannot take it
    heartbeat,  \* heartbeat[p]: p's jobs beat within STALE_AFTER; only a dead process stops beating
    executing,  \* executing[j]: a live process is running j right now
    canary,     \* canary[a]: application a has a canary policy
    claimedCanary, \* claimedCanary[j]: j was claimed as a deploy of an application with a policy (jobs.canary, set by claim_one)
    owners,     \* owners[p]: the claimed_by values recover() read
    gone        \* gone[p]: the owners whose liveness lock recover() could take

vars == <<status, claimedBy, phase, liveness, heartbeat, executing, canary, claimedCanary, owners, gone>>

Apps == {App[j] : j \in Jobs}
Exempt(j) == Kind[j] = "preview"
Running == {j \in Jobs : status[j] = "running"}

TypeOK ==
    /\ status \in [Jobs -> {"queued", "running", "done", "failed"}]
    /\ claimedBy \in [Jobs -> Procs \cup {"none"}]
    /\ phase \in [Procs -> {"new", "locked", "read", "probed", "up", "dead"}]
    /\ liveness \in [Procs -> BOOLEAN]
    /\ heartbeat \in [Procs -> BOOLEAN]
    /\ executing \in [Jobs -> BOOLEAN]
    /\ canary \in [Apps -> BOOLEAN]
    /\ claimedCanary \in [Jobs -> BOOLEAN]
    /\ owners \in [Procs -> SUBSET Procs]
    /\ gone \in [Procs -> SUBSET Procs]

Init ==
    /\ status = [j \in Jobs |-> "queued"]
    /\ claimedBy = [j \in Jobs |-> "none"]
    /\ phase = [p \in Procs |-> "new"]
    /\ liveness = [p \in Procs |-> FALSE]
    /\ heartbeat = [p \in Procs |-> TRUE]
    /\ executing = [j \in Jobs |-> FALSE]
    /\ canary \in [Apps -> BOOLEAN]
    /\ claimedCanary = [j \in Jobs |-> FALSE]
    /\ owners = [p \in Procs |-> {}]
    /\ gone = [p \in Procs |-> {}]

(* worker.rs:take_liveness, at start: SELECT pg_advisory_lock(instance) on a dedicated connection. *)
RecoverLock(p) ==
    /\ phase[p] = "new"
    /\ liveness' = [liveness EXCEPT ![p] = TRUE]
    /\ phase' = [phase EXCEPT ![p] = "locked"]
    /\ UNCHANGED <<claimedCanary, status, claimedBy, executing, canary, owners, gone, heartbeat>>

(* worker.rs:reap, first statement: the owners of running jobs whose heartbeat is stale, other than
   this process. After the start, the keeper runs it again every beat, so a process may begin it
   again from "up". *)
RecoverRead(p) ==
    /\ phase[p] \in {"locked", "up"}
    /\ owners' = [owners EXCEPT ![p] =
        {claimedBy[j] : j \in {r \in Running : claimedBy[r] # p /\ (claimedBy[r] = "none" \/ ~heartbeat[claimedBy[r]])}}]
    /\ phase' = [phase EXCEPT ![p] = "read"]
    /\ UNCHANGED <<claimedCanary, status, claimedBy, liveness, executing, canary, gone, heartbeat>>

(* worker.rs:reap, loop: SELECT pg_try_advisory_lock(owner); free means the owner is gone. *)
RecoverProbe(p) ==
    /\ phase[p] = "read"
    /\ gone' = [gone EXCEPT ![p] = {o \in owners[p] \ {"none"} : ~liveness[o]}]
    /\ phase' = [phase EXCEPT ![p] = "probed"]
    /\ UNCHANGED <<claimedCanary, status, claimedBy, liveness, executing, canary, owners, heartbeat>>

(* worker.rs:reap: UPDATE jobs SET status = 'failed' WHERE status = 'running' AND claimed_by = ANY(gone). *)
RecoverFail(p) ==
    /\ phase[p] = "probed"
    /\ status' = [j \in Jobs |->
        IF status[j] = "running" /\ claimedBy[j] \in gone[p] THEN "failed" ELSE status[j]]
    /\ phase' = [phase EXCEPT ![p] = "up"]
    /\ UNCHANGED <<claimedCanary, claimedBy, liveness, executing, canary, owners, gone, heartbeat>>

(* worker.rs:claim_one: the UPDATE ... WHERE id = (SELECT ... FOR UPDATE SKIP LOCKED LIMIT 1), inside
   claim()'s transaction under pg_advisory_xact_lock(CLAIM_LOCK), so each claim reads what the last wrote. *)
Claim(p, j) ==
    /\ phase[p] = "up"
    /\ status[j] = "queued"
    \* AND NOT EXISTS (running r with r.lock_key = j.lock_key)
    /\ \A r \in Running : LockKey[r] # LockKey[j]
    \* AND (j.kind IN exempt OR running non-exempt jobs on j's server < $1)
    /\ \/ Exempt(j)
       \/ Cardinality({r \in Running : Server[r] = Server[j] /\ ~Exempt(r)}) < MAX
    \* AND NOT (j is a deploy of a canary application AND a running deploy of j's server was claimed
    \* as a canary: r.canary, the policy as the claim read it, not the application's policy now)
    /\ ~(Kind[j] = "deploy" /\ canary[App[j]]
         /\ \E r \in Running : Kind[r] = "deploy" /\ Server[r] = Server[j] /\ claimedCanary[r])
    \* SET canary = (j is a deploy AND its application has a policy), in the same statement
    /\ claimedCanary' = [claimedCanary EXCEPT ![j] = Kind[j] = "deploy" /\ canary[App[j]]]
    /\ status' = [status EXCEPT ![j] = "running"]
    /\ claimedBy' = [claimedBy EXCEPT ![j] = p]
    /\ executing' = [executing EXCEPT ![j] = TRUE]
    /\ UNCHANGED <<phase, liveness, canary, owners, gone, heartbeat>>

(* worker.rs:store_outcome: UPDATE jobs SET status = $2 ... WHERE id = $1 AND status = 'running'; a job
   that is no longer running keeps its status. *)
Finish(p, j) ==
    /\ executing[j] /\ claimedBy[j] = p
    /\ status' = [status EXCEPT ![j] = IF status[j] = "running" THEN "done" ELSE status[j]]
    /\ executing' = [executing EXCEPT ![j] = FALSE]
    /\ UNCHANGED <<claimedCanary, claimedBy, phase, liveness, canary, owners, gone, heartbeat>>

(* The process dies: its connections close, so its advisory lock is released, and its jobs stop. *)
Crash(p) ==
    /\ phase[p] \notin {"new", "dead"}
    /\ phase' = [phase EXCEPT ![p] = "dead"]
    /\ liveness' = [liveness EXCEPT ![p] = FALSE]
    /\ executing' = [j \in Jobs |-> IF claimedBy[j] = p THEN FALSE ELSE executing[j]]
    /\ UNCHANGED <<claimedCanary, status, claimedBy, canary, owners, gone, heartbeat>>

(* Fault: the connection that holds the advisory lock drops while the process keeps running its jobs. *)
DropLiveness(p) ==
    /\ ConnectionLoss
    /\ liveness[p]
    /\ phase[p] # "dead"
    /\ liveness' = [liveness EXCEPT ![p] = FALSE]
    /\ UNCHANGED <<claimedCanary, status, claimedBy, phase, executing, canary, owners, gone, heartbeat>>

(* worker.rs:keep: the liveness connection answers no more, so the process takes the lock again. *)
Relock(p) ==
    /\ ConnectionLoss
    /\ phase[p] \in {"locked", "read", "probed", "up"}
    /\ ~liveness[p]
    /\ liveness' = [liveness EXCEPT ![p] = TRUE]
    /\ UNCHANGED <<claimedCanary, status, claimedBy, phase, executing, canary, owners, gone, heartbeat>>

(* A dead process stops beating, and STALE_AFTER passes. A live process always beats (worker.rs:keep
   runs on its own task over the pool, not over the liveness connection). *)
Expire(p) ==
    /\ phase[p] = "dead"
    /\ heartbeat[p]
    /\ heartbeat' = [heartbeat EXCEPT ![p] = FALSE]
    /\ UNCHANGED <<claimedCanary, status, claimedBy, phase, liveness, executing, canary, owners, gone>>

(* Fault: an application's canary policy is set or cleared while its deploy runs (applications.canary).
   A deploy builds its spec from the policy only when its job was claimed with one
   (canary::claimed_plain), so a policy set after the claim waits for the next deploy. *)
ToggleCanary(a) ==
    /\ CanaryToggles
    /\ canary' = [canary EXCEPT ![a] = ~canary[a]]
    /\ UNCHANGED <<claimedCanary, status, claimedBy, phase, liveness, executing, owners, gone, heartbeat>>

Next ==
    \/ \E p \in Procs : RecoverLock(p) \/ RecoverRead(p) \/ RecoverProbe(p) \/ RecoverFail(p)
                        \/ Crash(p) \/ DropLiveness(p) \/ Relock(p) \/ Expire(p)
    \/ \E p \in Procs, j \in Jobs : Claim(p, j) \/ Finish(p, j)
    \/ \E a \in Apps : ToggleCanary(a)

Spec == Init /\ [][Next]_vars

----------------------------------------------------------------------------
(* Safety *)

OneRunningPerLockKey ==
    \A j1, j2 \in Running : j1 # j2 => LockKey[j1] # LockKey[j2]

ServerCap ==
    \A s \in Servers :
        Cardinality({j \in Running : Server[j] = s /\ ~Exempt(j)}) <= MAX

OneCanaryPerServer ==
    \A s \in Servers :
        Cardinality({j \in Running : Server[j] = s /\ Kind[j] = "deploy" /\ claimedCanary[j]}) <= 1

NoLiveJobFailed ==
    \A j \in Jobs : executing[j] => status[j] = "running"

(* Instance data for the .cfg files: Kind <- KindDef and so on. *)
KindDef == [j \in Jobs |-> IF j = "j3" THEN "preview" ELSE "deploy"]
LockKeyDef == [j \in Jobs |-> IF j = "j2" THEN "k2" ELSE "k1"]
ServerDef == [j \in Jobs |-> "s1"]
AppDef == [j \in Jobs |-> IF j = "j2" THEN "a2" ELSE "a1"]
=============================================================================
