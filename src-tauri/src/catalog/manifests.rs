use super::{
    artwork_manifest_from_detail, merge_manifest_only_entries, AppError, ArtworkManifest, Catalog,
    Result,
};
use crate::manifest::{read_json_manifest, write_json_manifest, write_new_json_manifest};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const ARTWORK_PROJECTION_KIND: &str = "artwork";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestProjectionIssue {
    pub owner_kind: String,
    pub owner_stable_id: String,
    pub owner_id: Option<i64>,
    pub manifest_path: PathBuf,
    pub error: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct ManifestRepairReport {
    pub repaired: usize,
    pub failed: usize,
    pub messages: Vec<String>,
}

pub struct ManifestProjector<'a> {
    catalog: &'a Catalog,
}

impl<'a> ManifestProjector<'a> {
    pub fn new(catalog: &'a Catalog) -> Self {
        Self { catalog }
    }

    pub fn project_artwork(&self, artwork_id: i64) -> Result<()> {
        self.project_artwork_internal(artwork_id, false, None)
    }

    pub fn project_new_artwork(&self, artwork_id: i64) -> Result<()> {
        self.project_artwork_internal(artwork_id, false, Some(false))
    }

    pub fn reconcile_artwork(&self, artwork_id: i64) -> Result<()> {
        self.project_artwork_internal(artwork_id, true, Some(true))
    }

    fn project_artwork_internal(
        &self,
        artwork_id: i64,
        preserve_manifest_only: bool,
        overwrite: Option<bool>,
    ) -> Result<()> {
        let conn = self.catalog.lock()?;
        let (manifest_path, mut manifest) =
            self.artwork_manifest_for_write_locked(&conn, artwork_id)?;
        if preserve_manifest_only {
            if let Ok(existing) = read_json_manifest::<ArtworkManifest>(&manifest_path) {
                merge_manifest_only_entries(&mut manifest, existing);
            }
        }

        match write_artwork_manifest(&manifest_path, &manifest, overwrite) {
            Ok(()) => {
                Catalog::clear_manifest_projection_dirty(&conn, ARTWORK_PROJECTION_KIND, artwork_id)
            }
            Err(error) => {
                let message = error.to_string();
                let _ = Catalog::mark_manifest_projection_dirty(
                    &conn,
                    ARTWORK_PROJECTION_KIND,
                    artwork_id,
                    &manifest_path,
                    &message,
                );
                Err(AppError::Message(message))
            }
        }
    }

    pub(super) fn write_metadata_locked(&self, conn: &Connection, artwork_id: i64) -> Result<()> {
        let (path, manifest) = self.artwork_manifest_for_write_locked(conn, artwork_id)?;
        // The savepoint restores the previous diagnostic if the file write fails.
        Catalog::clear_manifest_projection_dirty(conn, ARTWORK_PROJECTION_KIND, artwork_id)?;
        write_artwork_manifest(&path, &manifest, None)
    }

    pub(crate) fn artwork_manifest_for_write(
        &self,
        artwork_id: i64,
    ) -> Result<(PathBuf, ArtworkManifest)> {
        let conn = self.catalog.lock()?;
        self.artwork_manifest_for_write_locked(&conn, artwork_id)
    }

    fn artwork_manifest_for_write_locked(
        &self,
        conn: &Connection,
        artwork_id: i64,
    ) -> Result<(PathBuf, ArtworkManifest)> {
        let (detail, _) = self.catalog.artwork_detail_locked(conn, artwork_id)?;
        let Some(manifest_path) = self
            .catalog
            .artwork_manifest_path_locked(conn, artwork_id)?
        else {
            return Err(AppError::Message(format!(
                "Artwork {} does not have an .oaartwork manifest path",
                detail.canonical_id
            )));
        };
        let asset_folder = manifest_path
            .parent()
            .unwrap_or(&manifest_path)
            .to_path_buf();
        let mut manifest = artwork_manifest_from_detail(&detail, &asset_folder);
        manifest.external_links = Catalog::retained_oaa_links_locked(
            conn,
            "artwork",
            artwork_id,
            manifest.external_links,
        )?;
        for (key, value) in Catalog::oaa_extension_blocks_locked(conn, "artwork", artwork_id)? {
            manifest.extensions.entry(key).or_insert(value);
        }
        if let Some(public) = &mut manifest.public_metadata {
            for (key, value) in
                Catalog::oaa_extension_blocks_locked(conn, "artwork_public_metadata", artwork_id)?
            {
                public.extensions.insert(key, value);
            }
        }
        let private_extensions =
            Catalog::oaa_extension_blocks_locked(conn, "artwork_private_metadata", artwork_id)?;
        if !private_extensions.is_empty() {
            let private = manifest.private_metadata.get_or_insert_with(|| {
                crate::manifest::ArtworkPrivateMetadata {
                    purchase_price: None,
                    estimated_value: None,
                    purchase_date: None,
                    provenance: None,
                    personal_notes: None,
                    extensions: Default::default(),
                }
            });
            private.extensions.extend(private_extensions);
        }
        for file in &mut manifest.files {
            if let Some((prefix, id)) = file.id.split_once('-') {
                if let Ok(id) = id.parse() {
                    Catalog::restore_oaa_file_locked(
                        conn,
                        if prefix == "derived" {
                            "derived_asset"
                        } else {
                            "file_asset"
                        },
                        id,
                        file,
                    )?;
                }
            }
        }
        Ok((manifest_path, manifest))
    }
}

fn write_artwork_manifest(
    path: &Path,
    manifest: &ArtworkManifest,
    overwrite: Option<bool>,
) -> Result<()> {
    if overwrite.unwrap_or_else(|| path.exists()) {
        write_json_manifest(path, manifest)
    } else {
        write_new_json_manifest(path, manifest)
    }
}

pub struct ManifestRepairService<'a> {
    catalog: &'a Catalog,
}

impl<'a> ManifestRepairService<'a> {
    pub fn new(catalog: &'a Catalog) -> Self {
        Self { catalog }
    }

    pub fn repair_dirty_projections(&self) -> Result<ManifestRepairReport> {
        let projector = ManifestProjector::new(self.catalog);
        let mut report = ManifestRepairReport::default();
        for issue in self.catalog.dirty_manifest_projections()? {
            if issue.owner_kind != ARTWORK_PROJECTION_KIND {
                report.failed += 1;
                report.messages.push(format!(
                    "Unsupported dirty manifest projection kind: {} {}",
                    issue.owner_kind, issue.owner_stable_id
                ));
                continue;
            }
            let Some(artwork_id) = self
                .catalog
                .artwork_id_for_manifest_path(&issue.manifest_path)?
            else {
                report.failed += 1;
                report.messages.push(format!(
                    "Artwork {} is not currently loaded; its failed manifest write remains recorded at {}",
                    issue.owner_stable_id,
                    issue.manifest_path.display()
                ));
                continue;
            };
            match projector.reconcile_artwork(artwork_id) {
                Ok(()) => report.repaired += 1,
                Err(error) => {
                    report.failed += 1;
                    report.messages.push(format!(
                        "Failed to repair {} {}: {}",
                        issue.owner_kind, issue.owner_stable_id, error
                    ));
                }
            }
        }
        Ok(report)
    }
}

impl Catalog {
    fn mark_manifest_projection_dirty(
        conn: &Connection,
        owner_kind: &str,
        owner_id: i64,
        manifest_path: &std::path::Path,
        error: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let owner_stable_id = match owner_kind {
            ARTWORK_PROJECTION_KIND => conn
                .query_row(
                    "SELECT COALESCE(artwork_stable_id, canonical_id) FROM artwork WHERE id = ?1",
                    params![owner_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .unwrap_or_else(|| format!("{owner_kind}:{owner_id}")),
            _ => format!("{owner_kind}:{owner_id}"),
        };
        conn.execute(
            "INSERT INTO manifest_projection_state
             (owner_kind, owner_stable_id, owner_id, manifest_path, error, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(owner_kind, manifest_path) DO UPDATE SET
               owner_stable_id = excluded.owner_stable_id,
               owner_id = excluded.owner_id,
               error = excluded.error,
               updated_at = excluded.updated_at",
            params![
                owner_kind,
                owner_stable_id,
                owner_id,
                manifest_path.to_string_lossy(),
                error,
                now
            ],
        )?;
        Ok(())
    }

    fn clear_manifest_projection_dirty(
        conn: &Connection,
        owner_kind: &str,
        owner_id: i64,
    ) -> Result<()> {
        let manifest_path = match owner_kind {
            ARTWORK_PROJECTION_KIND => conn
                .query_row(
                    "SELECT artwork_manifest_path FROM artwork WHERE id = ?1",
                    params![owner_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten(),
            _ => None,
        };
        conn.execute(
            "DELETE FROM manifest_projection_state
             WHERE owner_kind = ?1
               AND ((?2 IS NOT NULL AND manifest_path = ?2) OR owner_id = ?3)",
            params![owner_kind, manifest_path, owner_id],
        )?;
        Ok(())
    }

    pub fn dirty_manifest_projections(&self) -> Result<Vec<ManifestProjectionIssue>> {
        let conn = self.lock()?;
        let mut statement = conn.prepare(
            "SELECT owner_kind, owner_stable_id, owner_id, manifest_path, error, updated_at
             FROM manifest_projection_state
             ORDER BY updated_at, owner_kind, owner_stable_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(ManifestProjectionIssue {
                owner_kind: row.get(0)?,
                owner_stable_id: row.get(1)?,
                owner_id: row.get(2)?,
                manifest_path: PathBuf::from(row.get::<_, String>(3)?),
                error: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(AppError::from)
    }

    fn artwork_id_for_manifest_path(&self, manifest_path: &std::path::Path) -> Result<Option<i64>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id FROM artwork WHERE artwork_manifest_path = ?1",
            params![manifest_path.to_string_lossy()],
            |row| row.get(0),
        )
        .optional()
        .map_err(AppError::from)
    }
}
