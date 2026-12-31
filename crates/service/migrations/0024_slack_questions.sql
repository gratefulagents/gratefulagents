-- Once the private question is posted, its sealed quote waits off the queue.
ALTER TABLE slack_inbox ADD COLUMN question TEXT;
ALTER TABLE slack_inbox ADD COLUMN draft BLOB;
CREATE UNIQUE INDEX slack_questions ON slack_inbox (installation, question)
    WHERE question IS NOT NULL;
