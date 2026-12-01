-- iCloud and other IMAP accounts sign in with a password and are polled.
-- They have no provider push subscription, so the webhook trigger skips them.
CREATE OR REPLACE FUNCTION schedule_postmere_provider_webhook() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.provider NOT IN ('gmail','microsoft') THEN
        RETURN NEW;
    END IF;
    IF TG_OP='INSERT' OR OLD.disabled_at IS DISTINCT FROM NEW.disabled_at OR OLD.status IS DISTINCT FROM NEW.status THEN
        INSERT INTO provider_webhooks(account_id,workspace_id,user_id,provider,mailbox_hash,enabled)
        VALUES(NEW.id,NEW.workspace_id,NEW.user_id,NEW.provider,sha256(convert_to(lower(NEW.email),'UTF8')),NEW.disabled_at IS NULL AND NEW.status='connected')
        ON CONFLICT(account_id) DO UPDATE SET enabled=excluded.enabled,
            generation=provider_webhooks.generation+1,renew_at=clock_timestamp(),lease_until=NULL,attempts=0;
        IF NEW.disabled_at IS NOT NULL OR NEW.status<>'connected' THEN
            DELETE FROM mail_sync_signals WHERE account_id=NEW.id;
        END IF;
    END IF;
    RETURN NEW;
END $$;
