DELETE FROM role_permissions WHERE permission_id IN (SELECT id FROM permissions WHERE resource = 'sandbox');
DELETE FROM permissions WHERE resource = 'sandbox';
DELETE FROM team_quotas WHERE kind = 'sandboxes';
DELETE FROM quota_levels WHERE kind = 'sandboxes';
DROP TABLE sandbox_team_runtimes;
DROP TABLE sandboxes;
