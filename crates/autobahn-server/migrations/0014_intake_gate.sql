-- Per-actor intake gate (AB-155). A `held` actor's tasks are created
-- proposed: in backlog and refused by claim_task until a trusted actor
-- accepts them with accept_task. Every actor that exists when this runs is
-- `trusted`, so current tokens behave as before.
ALTER TABLE actors ADD COLUMN intake TEXT NOT NULL DEFAULT 'trusted'
    CHECK (intake IN ('trusted', 'held'));

-- 1 while a task created by a held actor waits for acceptance. A column, not
-- a label, so the creator cannot clear it with update_task.
ALTER TABLE tasks ADD COLUMN proposed INTEGER NOT NULL DEFAULT 0;

-- 1 if the actor may accept proposed tasks with accept_task. Worker actors
-- may not: an actor that has ever recorded an attempt (attempts.actor_id,
-- the token autobahn-client's dispatch runs a worker with) starts at 0,
-- every other actor at 1.
ALTER TABLE actors ADD COLUMN can_accept INTEGER NOT NULL DEFAULT 1;
UPDATE actors SET can_accept = 0 WHERE id IN (SELECT actor_id FROM attempts);

-- 1 if the actor may take a lease with claim_task. An actor with 0 can
-- create (held: propose) tasks, write handoffs and notes, but does no task
-- work. Every actor that exists when this runs keeps 1.
ALTER TABLE actors ADD COLUMN can_claim INTEGER NOT NULL DEFAULT 1;
