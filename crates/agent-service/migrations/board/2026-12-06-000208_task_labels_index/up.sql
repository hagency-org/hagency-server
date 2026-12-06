-- The task list tests JSONB array membership with the ? operator.
CREATE INDEX tasks_labels ON hagency_project_v1.tasks USING gin (labels);
