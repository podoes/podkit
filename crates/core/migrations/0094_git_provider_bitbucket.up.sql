-- Bitbucket Cloud as a kind of git provider.
ALTER TABLE git_providers DROP CONSTRAINT git_providers_kind_check;
ALTER TABLE git_providers
	ADD CONSTRAINT git_providers_kind_check CHECK (kind IN ('github_app', 'gitlab', 'gitea', 'bitbucket'));
