-- Keep operations after their project row is deleted (#1001). The finalize job
-- now deletes the `projects` row when a project delete finishes, which would
-- cascade away the project's operations (the history behind the provisioning
-- times and the delete trail). `operations.project_id` stays as plain data, like
-- `audit_log.project_id`: no foreign key, so history outlives the project.
-- Safe to re-run: `if exists` skips the drop once it is gone.
alter table operations drop constraint if exists operations_project_id_fkey;
