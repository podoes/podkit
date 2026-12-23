-- Where the team left the nodes of a canvas, relative to their environment's frame. A node
-- without a row is placed by the computed layout.
CREATE TABLE canvas_positions (
	node_kind TEXT NOT NULL,
	node_id BIGINT NOT NULL,
	environment_id BIGINT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
	x INTEGER NOT NULL,
	y INTEGER NOT NULL,
	updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
	PRIMARY KEY (node_kind, node_id)
);
CREATE INDEX idx_canvas_positions_environment_id ON canvas_positions (environment_id);

-- A node is a row of one of several tables, so no foreign key can cascade: every table a
-- node can come from has this trigger (a test holds each node kind to it).
CREATE FUNCTION forget_canvas_position() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
	DELETE FROM canvas_positions WHERE node_kind = TG_ARGV[0] AND node_id = OLD.id;
	RETURN OLD;
END
$$;

CREATE TRIGGER applications_forget_canvas_position AFTER DELETE ON applications
	FOR EACH ROW EXECUTE FUNCTION forget_canvas_position('application');
CREATE TRIGGER databases_forget_canvas_position AFTER DELETE ON databases
	FOR EACH ROW EXECUTE FUNCTION forget_canvas_position('database');
CREATE TRIGGER models_forget_canvas_position AFTER DELETE ON models
	FOR EACH ROW EXECUTE FUNCTION forget_canvas_position('model');
CREATE TRIGGER stacks_forget_canvas_position AFTER DELETE ON stacks
	FOR EACH ROW EXECUTE FUNCTION forget_canvas_position('stack');
