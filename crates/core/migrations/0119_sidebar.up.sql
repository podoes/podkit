-- How one member arranged the sidebar of one team: favourites, folders and what they opened
-- last. Every row hangs off the membership, so leaving the team (or deleting the team or the
-- account) takes it along, and off the project or resource it names, so it never outlives it.

-- The projects this person has arranged. Until one is here its folders are the defaults,
-- which are not stored; once it is, no folder means no folder.
CREATE TABLE sidebar_spaces (
	team_id BIGINT NOT NULL,
	user_id BIGINT NOT NULL,
	project_id BIGINT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
	PRIMARY KEY (user_id, project_id),
	FOREIGN KEY (team_id, user_id) REFERENCES team_members (team_id, user_id) ON DELETE CASCADE
);
CREATE INDEX idx_sidebar_spaces_project ON sidebar_spaces (project_id);

CREATE TABLE sidebar_folders (
	id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
	team_id BIGINT NOT NULL,
	user_id BIGINT NOT NULL,
	project_id BIGINT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
	name VARCHAR(40) NOT NULL,
	position INTEGER NOT NULL,
	open BOOLEAN NOT NULL DEFAULT TRUE,
	FOREIGN KEY (team_id, user_id) REFERENCES team_members (team_id, user_id) ON DELETE CASCADE
);
CREATE INDEX idx_sidebar_folders_user ON sidebar_folders (user_id, team_id);
CREATE INDEX idx_sidebar_folders_project ON sidebar_folders (project_id);

-- One row per person and resource, holding whatever is true of it: a favourite (its place in
-- the grid), in a folder, or opened lately. Four columns, not a kind and an id, so that each
-- is a foreign key and the row goes with its resource.
CREATE TABLE sidebar_resources (
	id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
	team_id BIGINT NOT NULL,
	user_id BIGINT NOT NULL,
	application_id BIGINT REFERENCES applications (id) ON DELETE CASCADE,
	database_id BIGINT REFERENCES databases (id) ON DELETE CASCADE,
	model_id BIGINT REFERENCES models (id) ON DELETE CASCADE,
	stack_id BIGINT REFERENCES stacks (id) ON DELETE CASCADE,
	favourite_position INTEGER,
	folder_id BIGINT REFERENCES sidebar_folders (id) ON DELETE SET NULL,
	opened_at TIMESTAMPTZ,
	CONSTRAINT sidebar_resources_one_resource
		CHECK (num_nonnulls(application_id, database_id, model_id, stack_id) = 1),
	FOREIGN KEY (team_id, user_id) REFERENCES team_members (team_id, user_id) ON DELETE CASCADE
);
CREATE UNIQUE INDEX sidebar_resources_key ON sidebar_resources (
	user_id, (COALESCE(application_id, 0)), (COALESCE(database_id, 0)),
	(COALESCE(model_id, 0)), (COALESCE(stack_id, 0))
);
CREATE INDEX idx_sidebar_resources_application ON sidebar_resources (application_id)
	WHERE application_id IS NOT NULL;
CREATE INDEX idx_sidebar_resources_database ON sidebar_resources (database_id)
	WHERE database_id IS NOT NULL;
CREATE INDEX idx_sidebar_resources_model ON sidebar_resources (model_id)
	WHERE model_id IS NOT NULL;
CREATE INDEX idx_sidebar_resources_stack ON sidebar_resources (stack_id)
	WHERE stack_id IS NOT NULL;
CREATE INDEX idx_sidebar_resources_folder ON sidebar_resources (folder_id)
	WHERE folder_id IS NOT NULL;
