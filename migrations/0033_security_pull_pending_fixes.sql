-- Keep the image identity and complete fix set until test boot finishes.
alter table image_builds add column security_pull_plan jsonb;
