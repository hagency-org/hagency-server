-- The task list tests JSONB array membership with the ? operator.
CREATE INDEX IF NOT EXISTS tasks_labels ON hagency_project_v1.tasks USING gin (labels);
