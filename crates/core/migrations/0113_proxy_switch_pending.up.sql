-- A reverse-proxy switch that has not reached its end. Set in the same statement that stores the
-- new choice, cleared when the agent has set the proxy up; the status sync finishes a switch that
-- is still marked (the control plane stopped, the agent failed).
ALTER TABLE servers ADD COLUMN ingress_proxy_pending BOOLEAN NOT NULL DEFAULT FALSE;
