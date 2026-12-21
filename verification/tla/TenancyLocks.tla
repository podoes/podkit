--------------------------- MODULE TenancyLocks ---------------------------
(***************************************************************************)
(* The row locks of the transactions that create something in a team, and  *)
(* of the one that deletes the team, at the granularity of their SQL       *)
(* statements: who holds which lock, who waits, and what each sees.        *)
(*                                                                         *)
(* A lock is on a row or an advisory key. "K" is FOR KEY SHARE, which a    *)
(* foreign key takes on the row it points at: K and K do not conflict, X   *)
(* conflicts with everything. A transaction that waits for a lock keeps    *)
(* what it holds, so a cycle of waits is a deadlock, which TLC reports     *)
(* (this model is run without -deadlock; a finished system stutters).      *)
(***************************************************************************)
EXTENDS Naturals, Sequences

CONSTANTS
    Limit,           \* the team's quota for applications
    OldInviteOrder,  \* an invite is locked before the team (what teams::hold fixed)
    NoTeamHold,      \* creates skip teams::hold
    UnlockedQuota,   \* creates skip the quota advisory lock
    OldPreviewOrder  \* a preview locks the application it copies before the server (what servers::hold fixed)

Txs == {"rm", "app", "preview", "inv", "ql", "srm"}
Res == {"T", "P", "S", "Qa", "Qr", "I", "A"}   \* team row, project row, server row, quota advisory key, quota rows, invite rows, the application a preview copies

VARIABLES
    pc,         \* pc[t]: index of the next step of t
    lk,         \* lk[t][r] in {"-", "K", "X"}
    teamLive,   \* the team row exists (committed)
    committed,  \* committed applications
    pending,    \* pending[t]: t has inserted a row it has not committed
    outcome     \* outcome[t] in {"running", "committed", "refused", "notfound", "fkerror"}

vars == <<pc, lk, teamLive, committed, pending, outcome>>

L(r, m) == [op |-> "L", res |-> r, mode |-> m]
FK == [op |-> "FK", res |-> "T", mode |-> "K"]
Step(o) == [op |-> o, res |-> "T", mode |-> "-"]

\* Teams: crates/core/src/admin/service.rs remove_team locks the team, its projects and its
\* servers, refuses while anything is left, and deletes the team row, whose cascade takes the
\* invites and quota rows with it.
\* Create: applications/service.rs create (teams::hold, lock_and_check, then the insert whose
\* foreign keys take the project and the server).
\* Preview: previews/build.rs (teams::hold, projects::hold, lock_and_check, insert).
\* Invite accept: members/invites.rs lock (the invite, then teams::hold in the fixed order).
\* Quota write: quotas/service.rs write_limits (teams::hold, then the quota rows).
\* Server delete: servers/service.rs remove locks the server and then checks the rows that
\* restrict it (an application the preview holds `FOR UPDATE` conflicts with that check). Its
\* refusal and its delete end the same way here: only the order of the locks is modelled.
Prog(t) ==
    CASE t = "rm" ->
            <<L("T", "X"), L("P", "X"), L("S", "X"), Step("Chk"),
              L("I", "X"), L("Qr", "X"), Step("Del"), Step("Commit")>>
      [] t = "app" ->
            (IF NoTeamHold THEN <<>> ELSE <<L("T", "K")>>)
            \o (IF UnlockedQuota THEN <<>> ELSE <<L("Qa", "X")>>)
            \o <<Step("Quota"), L("P", "K"), L("S", "K"), FK, Step("Ins"), Step("Commit")>>
      [] t = "preview" ->
            (IF NoTeamHold THEN <<>> ELSE <<L("T", "K")>>)
            \o <<L("P", "K")>>
            \o (IF UnlockedQuota THEN <<>> ELSE <<L("Qa", "X")>>)
            \o <<Step("Quota")>>
            \o (IF OldPreviewOrder THEN <<L("A", "X"), L("S", "K")>> ELSE <<L("S", "K"), L("A", "X")>>)
            \o <<FK, Step("Ins"), Step("Commit")>>
      [] t = "inv" ->
            (IF OldInviteOrder THEN <<L("I", "X"), L("T", "K")>> ELSE <<L("T", "K"), L("I", "X")>>)
            \o <<FK, Step("Commit")>>
      [] t = "ql" ->
            <<L("T", "K"), L("Qr", "X"), Step("Commit")>>
      [] t = "srm" ->
            <<L("S", "X"), L("A", "K"), Step("Commit")>>

Held(t, r, m) == lk[t][r] = "X" \/ (lk[t][r] = "K" /\ m = "K")

Conflicts(t, r, m) ==
    \E u \in Txs \ {t} : lk[u][r] # "-" /\ (m = "X" \/ lk[u][r] = "X")

Release(t) == lk' = [lk EXCEPT ![t] = [r \in Res |-> "-"]]

Next1(t) ==
    LET s == Prog(t)[pc[t]]
    IN /\ outcome[t] = "running"
       /\ CASE s.op = "L" ->
                IF Held(t, s.res, s.mode)
                    THEN /\ pc' = [pc EXCEPT ![t] = @ + 1]
                         /\ UNCHANGED <<lk, teamLive, committed, pending, outcome>>
                ELSE /\ ~Conflicts(t, s.res, s.mode)
                     /\ IF s.res = "T" /\ ~teamLive
                           THEN \* the row is gone: NotFound
                                /\ outcome' = [outcome EXCEPT ![t] = "notfound"]
                                /\ Release(t)
                                /\ UNCHANGED <<pc, teamLive, committed, pending>>
                           ELSE /\ lk' = [lk EXCEPT ![t][s.res] = s.mode]
                                /\ pc' = [pc EXCEPT ![t] = @ + 1]
                                /\ UNCHANGED <<teamLive, committed, pending, outcome>>
          [] s.op = "FK" ->
                IF ~teamLive
                    THEN /\ outcome' = [outcome EXCEPT ![t] = "fkerror"]
                         /\ Release(t)
                         /\ UNCHANGED <<pc, teamLive, committed, pending>>
                ELSE IF Held(t, "T", "K")
                    THEN /\ pc' = [pc EXCEPT ![t] = @ + 1]
                         /\ UNCHANGED <<lk, teamLive, committed, pending, outcome>>
                ELSE /\ ~Conflicts(t, "T", "K")
                     /\ lk' = [lk EXCEPT ![t]["T"] = "K"]
                     /\ pc' = [pc EXCEPT ![t] = @ + 1]
                     /\ UNCHANGED <<teamLive, committed, pending, outcome>>
          [] s.op = "Quota" ->
                IF committed >= Limit
                    THEN /\ outcome' = [outcome EXCEPT ![t] = "refused"]
                         /\ Release(t)
                         /\ UNCHANGED <<pc, teamLive, committed, pending>>
                    ELSE /\ pc' = [pc EXCEPT ![t] = @ + 1]
                         /\ UNCHANGED <<lk, teamLive, committed, pending, outcome>>
          [] s.op = "Chk" ->
                IF committed > 0
                    THEN /\ outcome' = [outcome EXCEPT ![t] = "refused"]
                         /\ Release(t)
                         /\ UNCHANGED <<pc, teamLive, committed, pending>>
                    ELSE /\ pc' = [pc EXCEPT ![t] = @ + 1]
                         /\ UNCHANGED <<lk, teamLive, committed, pending, outcome>>
          [] s.op = "Ins" ->
                /\ pending' = [pending EXCEPT ![t] = TRUE]
                /\ pc' = [pc EXCEPT ![t] = @ + 1]
                /\ UNCHANGED <<lk, teamLive, committed, outcome>>
          [] s.op = "Del" ->
                /\ pc' = [pc EXCEPT ![t] = @ + 1]
                /\ UNCHANGED <<lk, teamLive, committed, pending, outcome>>
          [] s.op = "Commit" ->
                /\ outcome' = [outcome EXCEPT ![t] = "committed"]
                /\ Release(t)
                /\ committed' = committed + (IF pending[t] THEN 1 ELSE 0)
                /\ teamLive' = IF t = "rm" THEN FALSE ELSE teamLive
                /\ pending' = [pending EXCEPT ![t] = FALSE]
                /\ UNCHANGED pc

Init ==
    /\ pc = [t \in Txs |-> 1]
    /\ lk = [t \in Txs |-> [r \in Res |-> "-"]]
    /\ teamLive = TRUE
    /\ committed = 0
    /\ pending = [t \in Txs |-> FALSE]
    /\ outcome = [t \in Txs |-> "running"]

Done == /\ \A t \in Txs : outcome[t] # "running"
        /\ UNCHANGED vars

Next == Done \/ \E t \in Txs : Next1(t)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ pc \in [Txs -> Nat]
    /\ lk \in [Txs -> [Res -> {"-", "K", "X"}]]
    /\ teamLive \in BOOLEAN
    /\ committed \in Nat
    /\ outcome \in [Txs -> {"running", "committed", "refused", "notfound", "fkerror"}]

\* A create or an accepted invite never meets a foreign key that points at a deleted team (a 500).
NoForeignKeyError == \A t \in Txs : outcome[t] # "fkerror"

\* A team's applications never outlive it: the delete refuses while one is left.
NoDanglingRow == committed > 0 => teamLive

\* The quota check and the insert of two creates run one after the other.
QuotaHolds == committed <= Limit
=============================================================================
