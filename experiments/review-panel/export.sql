-- Read-only export of the attempts the experiment draws from (AB-53).
-- Run against the server's database, for example:
--   ssh autobahn 'sudo sqlite3 -readonly -json /var/lib/autobahn/autobahn.db' \
--     < experiments/review-panel/export.sql > "$AB53_DATA/attempts.json"
-- The output holds code and handoffs from private repositories: keep it in
-- the data directory, never in this repository.
--
-- Training setting: this selects the customer's training_opt_in. AB-49 made
-- the effective setting COALESCE(projects.training, customers.training_opt_in),
-- but the server the corpus was exported from (0.1.7) predates its migration
-- 0010, so projects.training does not exist there. Switch to the COALESCE once
-- the server runs 0.1.8 or later.
select p.key || '-' || t.number as ref,
       t.title,
       c.slug as customer,
       c.training_opt_in as training_in,
       a.id, a.outcome, a.model, a.worker, a.base_commit, a.commit_sha, a.branch,
       a.repo, a.diff, a.created_at,
       h.body as handoff,
       (select json_group_array(json_object(
                 'verdict', r.verdict, 'model', r.model, 'findings', json(r.findings),
                 'claims', json(r.claims), 'at', r.created_at))
          from reviews r where r.attempt_id = a.id) as reviews
  from attempts a
  join tasks t on t.id = a.task_id
  join projects p on p.id = t.project_id
  join customers c on c.id = p.customer_id
  left join handoffs h on h.id = a.handoff_id
 order by a.created_at;
