-- Whether the application of a deploy job had a canary policy when the job was claimed. The
-- one-canary-per-server rule is checked at the claim, so the deploy must not pick up a policy
-- set after it (`NULL`: not claimed yet, or not a deploy).
ALTER TABLE jobs ADD COLUMN canary BOOLEAN;
