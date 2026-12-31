-- Once the private question is posted, its sealed quote waits off the queue.
ALTER TABLE slack_inbox ADD COLUMN question TEXT;
ALTER TABLE slack_inbox ADD COLUMN draft BYTEA;
CREATE UNIQUE INDEX slack_questions ON slack_inbox (team, bot, owner, question)
    WHERE question IS NOT NULL;
