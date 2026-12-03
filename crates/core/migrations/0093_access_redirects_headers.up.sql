-- Redirects, custom headers and raw Traefik labels of an application, written as middlewares
-- and labels at the next deploy, like the rest of `access_rules`.
--
-- `redirect_rules` is `[{"regex": "...", "replacement": "..."}]`; `request_headers` and
-- `response_headers` are `{"Name": "value"}` objects (an empty value removes the header).
-- `raw_labels` are `key=value` Traefik labels that only a server administrator can set: empty
-- is off. The server validates all of them; the table keeps their shape.
ALTER TABLE access_rules
	ADD COLUMN redirect_https BOOLEAN NOT NULL DEFAULT FALSE,
	ADD COLUMN redirect_www BOOLEAN NOT NULL DEFAULT FALSE,
	ADD COLUMN redirect_permanent BOOLEAN NOT NULL DEFAULT TRUE,
	ADD COLUMN redirect_rules JSONB NOT NULL DEFAULT '[]',
	ADD COLUMN request_headers JSONB NOT NULL DEFAULT '{}',
	ADD COLUMN response_headers JSONB NOT NULL DEFAULT '{}',
	ADD COLUMN raw_labels TEXT[] NOT NULL DEFAULT '{}',
	ADD CONSTRAINT access_rules_redirect_rules_array CHECK (jsonb_typeof(redirect_rules) = 'array'),
	ADD CONSTRAINT access_rules_request_headers_object CHECK (jsonb_typeof(request_headers) = 'object'),
	ADD CONSTRAINT access_rules_response_headers_object CHECK (jsonb_typeof(response_headers) = 'object');
