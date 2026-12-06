-- A custom domain sends plain HTTP to HTTPS unless its application turns that off. Rows that
-- already exist keep what they have.
ALTER TABLE access_rules ALTER COLUMN redirect_https SET DEFAULT TRUE;
