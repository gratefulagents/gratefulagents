CREATE TABLE copilot_login PARTITION OF provider_logins FOR VALUES IN ('copilot');
