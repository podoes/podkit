DELETE FROM role_permissions WHERE permission_id IN (SELECT id FROM permissions WHERE resource = 'api_token');
DELETE FROM permissions WHERE resource = 'api_token';
DROP TABLE removed_team_members;
