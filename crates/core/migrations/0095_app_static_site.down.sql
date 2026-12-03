UPDATE applications SET build_strategy = 'dockerfile' WHERE build_strategy = 'static';
UPDATE applications SET build_strategy = 'nixpacks' WHERE build_strategy = 'railpack';
DROP TABLE app_static_site;
