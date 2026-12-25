DROP TABLE policy_ran;
ALTER TABLE previews DROP COLUMN password;
ALTER TABLE deployments DROP COLUMN policy_facts;
ALTER TABLE deployments DROP COLUMN policy_origin;
DROP TABLE policy_exceptions;
DROP TABLE policy_rules;
