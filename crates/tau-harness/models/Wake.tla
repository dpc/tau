------------------------------ MODULE Wake ------------------------------
EXTENDS Naturals, FiniteSets

\* Two independent projections of harness/tests/dispatch/runtime_scheduling.rs.
\* Run: nix build --no-link -L .#checks.x86_64-linux.wake
\* These are closed, finite workloads, not a starvation claim under new arrivals.
VARIABLES mode, beat,
          gate, pending, attempts, sent, failed, invalid,
          due, now, backlog, queued, wait, applied

scan == <<gate, pending, attempts, sent, failed, invalid>>
delivery == <<due, now, backlog, queued, wait, applied>>
vars == <<mode, beat, scan, delivery>>

\* interception.rs: drain_publish_idle_dispatches_for(None). Two distinct
\* committed occurrences A then B. No coalescing, discovery, compaction,
\* interception, shutdown or capacity rejection. A can be off branch or
\* context blocked indefinitely. Once released it stays selected and ready.
\* One optional render failure with repair by the following drain.
Agents == {"A", "B"}
InitScan ==
    /\ gate \in {"blocked", "dormant", "open"}
    /\ pending = Agents
    /\ attempts = {}
    /\ sent = [i \in Agents |-> 0]
    /\ failed = FALSE
    /\ invalid \in BOOLEAN

Release ==
    /\ mode = "scan" /\ gate # "open" /\ attempts = {}
    /\ gate' = "open"
    /\ UNCHANGED <<mode, beat, pending, attempts, sent, failed, invalid, delivery>>

\* Pick first actionable, not necessarily first queued. One microstep per
\* attempt; failed render excluded until end of scan. A fresh drain with
\* nothing actionable still advances the heartbeat, not the obligations.
Candidate ==
    LET ready == (pending \ attempts) \ (IF gate = "open" THEN {} ELSE {"A"})
    IN IF "A" \in ready THEN "A" ELSE IF "B" \in ready THEN "B" ELSE "-"

Drain ==
    /\ UNCHANGED <<gate, invalid>>
    /\ LET i == Candidate IN
       IF i = "-"
       THEN /\ attempts' = {}
            /\ UNCHANGED <<pending, sent, failed>>
       ELSE /\ attempts' = attempts \cup {i}
            /\ IF i = "A" /\ invalid /\ ~failed
               THEN /\ failed' = TRUE
                    /\ UNCHANGED <<pending, sent>>
               ELSE /\ pending' = pending \ {i}
                    /\ sent' = [sent EXCEPT ![i] = @ + 1]
                    /\ UNCHANGED failed

\* One foreground input wait with sibling still running. Two admissions at
\* tick zero in either order. Input delivery (due) starts at receipt; the
\* wait timeout starts at registration. backlog denotes 256 preceding passive prompts with the
\* same schedule (one full cohort); none may activate the wait. The sibling
\* prevents idle dispatch, so settlement must leave the target queued.
Timeout == 2
InitDelivery ==
    /\ due \in 0..3 /\ now = 0 /\ backlog \in BOOLEAN
    /\ queued = FALSE /\ wait = "none" /\ applied = FALSE

Tick ==
    /\ mode = "wait" /\ queued /\ wait # "none" /\ now < 3
    /\ now' = now + 1
    /\ UNCHANGED <<mode, beat, scan, due, backlog, queued, wait, applied>>

\* notification_delivery.rs: one cohort per turn, including on admission
\* with an installed wait. runtime_loop.rs compares deadlines, not wall
\* time: re-enter at the same deadline before processing a tied timeout.
Cohort ==
    /\ backlog' = FALSE
    /\ applied' = ~backlog
    /\ wait' = IF backlog THEN "pending" ELSE "input"

Deliver ==
    /\ UNCHANGED <<due, now>>
    /\ \/ /\ ~queued /\ queued' = TRUE
          /\ IF wait = "pending" /\ due = 0
             THEN Cohort
             ELSE UNCHANGED <<wait, backlog, applied>>
       \/ /\ wait = "none"
          \* Prospective registration sees the level, even behind backlog.
          /\ wait' = IF queued /\ due = 0 THEN "input" ELSE "pending"
          /\ UNCHANGED <<queued, backlog, applied>>
       \/ /\ queued /\ wait # "none" /\ UNCHANGED queued
          /\ IF wait = "pending" /\ ~applied /\ due <= now /\ due <= Timeout
             THEN Cohort
             ELSE /\ wait' = IF wait = "pending" /\ now >= Timeout
                             THEN "timeout" ELSE wait
                  /\ UNCHANGED <<backlog, applied>>

Init ==
    /\ beat = FALSE
    /\ \/ /\ mode = "scan" /\ InitScan
          /\ InitDelivery /\ due = 0 /\ ~backlog
       \/ /\ mode = "wait" /\ InitDelivery
          /\ InitScan /\ gate = "open" /\ ~invalid

Turn ==
    /\ UNCHANGED mode /\ beat' = ~beat
    /\ IF mode = "scan"
       THEN Drain /\ UNCHANGED delivery
       ELSE Deliver /\ UNCHANGED scan

\* Assume repeated scheduling opportunities (idle publication chain,
\* connected provider, healthy writes) and a progressing monotonic clock.
\* Neither Release, individual selection nor successful delivery is fair.
Spec == Init /\ [][Turn \/ Release \/ Tick]_vars /\ WF_vars(Turn) /\ WF_vars(Tick)

DispatchSafety ==
    /\ \A i \in Agents : sent[i] + Cardinality({i} \cap pending) = 1
    /\ gate # "open" => (sent["A"] = 0 /\ ~failed)

WaitSafety ==
    /\ wait = "input" => (queued /\ due <= now /\ due <= Timeout)
    /\ wait = "timeout" => (queued /\ now >= Timeout /\ due > Timeout)

Progress ==
    /\ (mode = "scan") ~> (sent["B"] = 1)
    /\ (mode = "scan" /\ gate = "open") ~> (sent["A"] = 1)
    /\ (mode = "wait") ~> (wait \in {"timeout", "input"})

\* Negative controls: in Candidate require pending = {"B"} for B;
\* in Cohort leave wait pending even when applying the target.
=============================================================================
