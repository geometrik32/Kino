UPDATE user_prefs SET desktop_quality = NULL WHERE lower(btrim(desktop_quality)) = 'ask';
UPDATE user_prefs SET mobile_quality = NULL WHERE lower(btrim(mobile_quality)) = 'ask';
