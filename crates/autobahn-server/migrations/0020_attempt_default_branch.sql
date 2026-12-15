-- The head of the remote's default branch when a group job started, beside
-- base_commit. When it differs from the base, work merged after the group was
-- made (an earlier slot's, say) was visible to the job. NULL outside a group,
-- and when the client did not record it.
ALTER TABLE attempts ADD COLUMN default_branch_commit TEXT;
