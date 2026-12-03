-- An application built as a static site: the image its build command runs in, the command,
-- and the directory it writes. A row is only read while the application's build strategy is
-- 'static'; changing the strategy back keeps it.
CREATE TABLE app_static_site (
	application_id BIGINT PRIMARY KEY REFERENCES applications(id) ON DELETE CASCADE,
	builder_image TEXT NOT NULL,
	build_command TEXT NOT NULL,
	output_dir TEXT NOT NULL,
	-- An unknown path answers with /index.html.
	spa BOOLEAN NOT NULL
);
