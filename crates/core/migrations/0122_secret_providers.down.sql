DROP TABLE application_secret_checks;
DROP TABLE deployment_secret_refs;
DROP TABLE secret_provider_assignments;
DROP TABLE secret_providers;
DELETE FROM permissions WHERE resource = 'secret_provider';
