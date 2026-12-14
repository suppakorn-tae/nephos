-- Catalog descriptions and admin titles survive re-seeding bundled manifests.
ALTER TABLE addons
  ADD COLUMN description text NOT NULL DEFAULT '',
  ADD COLUMN title_override text;
