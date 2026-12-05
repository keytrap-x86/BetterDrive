//! Les trois arbres du moteur : distant (`items`), local (`local_nodes`) et
//! synchronisé (`synced`, le dernier état sur lequel les deux côtés étaient d'accord).

use bd_model::RemoteItem;
use rusqlite::{params, OptionalExtension, Row};

use crate::{Result, Store};

pub(crate) const SCHEMA_V2: &str = r#"
ALTER TABLE drives ADD COLUMN scan_id INTEGER NOT NULL DEFAULT 0;

CREATE TABLE local_nodes (
    node_id      INTEGER PRIMARY KEY,
    drive_id     INTEGER NOT NULL REFERENCES drives(drive_id) ON DELETE CASCADE,
    -- NULL pour la racine du dossier synchronisé.
    parent_node  INTEGER REFERENCES local_nodes(node_id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    is_folder    INTEGER NOT NULL,
    size         INTEGER NOT NULL DEFAULT 0,
    mtime_ns     INTEGER NOT NULL DEFAULT 0,
    -- Identifiant du fichier sur le volume (inode), 0 si inconnu : détecte un
    -- fichier remplacé par un autre de même taille et de même date.
    file_id      INTEGER NOT NULL DEFAULT 0,
    -- Hash du contenu, effacé dès que le parcours voit un changement.
    hash         TEXT,
    present      INTEGER NOT NULL DEFAULT 1,
    dirty        INTEGER NOT NULL DEFAULT 1,
    seen_scan    INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX local_nodes_path ON local_nodes (drive_id, parent_node, name);
CREATE INDEX local_nodes_dirty ON local_nodes (drive_id) WHERE dirty = 1;

CREATE TABLE synced (
    drive_id          INTEGER NOT NULL REFERENCES drives(drive_id) ON DELETE CASCADE,
    remote_id         TEXT NOT NULL,
    node_id           INTEGER NOT NULL UNIQUE REFERENCES local_nodes(node_id) ON DELETE CASCADE,
    parent_remote_id  TEXT,
    name              TEXT NOT NULL,
    is_folder         INTEGER NOT NULL,
    hash              TEXT,
    etag              TEXT,
    local_size        INTEGER NOT NULL DEFAULT 0,
    local_mtime_ns    INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (drive_id, remote_id)
);
CREATE INDEX synced_parent ON synced (drive_id, parent_remote_id);
"#;

pub(crate) const SCHEMA_V4: &str = r#"
-- Recherche d'un enfant par nom, insensible à la casse comme OneDrive. Sans cet
-- index, chaque recherche relisait tous les enfants du dossier : quadratique
-- sur un dossier de 20 000 photos (mesuré sur un vrai compte, 2026-12-05).
DROP INDEX items_parent;
CREATE INDEX items_child ON items (drive_id, remote_parent_id, name COLLATE NOCASE);
"#;

pub(crate) const SCHEMA_V5: &str = r#"
-- Carnets OneNote : dossiers marqués « package » par Graph, à ne pas synchroniser
-- comme des dossiers. Les lignes déjà en base n'ont pas l'information : on
-- oublie le curseur delta pour que la prochaine lecture réénumère le drive.
ALTER TABLE items ADD COLUMN package INTEGER NOT NULL DEFAULT 0;
UPDATE drives SET delta_link = NULL, resume_link = NULL;
"#;

pub(crate) const SCHEMA_V6: &str = r#"
-- Numéro d'ordre du dernier changement distant de chaque élément. Les
-- intégrations système (File Provider, Cloud Files) demandent « quoi de neuf
-- depuis tel point ? » : le point est ce numéro.
ALTER TABLE items ADD COLUMN change_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE drives ADD COLUMN change_seq INTEGER NOT NULL DEFAULT 0;
CREATE INDEX items_seq ON items (drive_id, change_seq);
"#;

pub(crate) const SCHEMA_V3: &str = r#"
-- Nœud garé par le moteur sous un nom provisoire : ce n'est pas un renommage de l'utilisateur.
ALTER TABLE local_nodes ADD COLUMN parked INTEGER NOT NULL DEFAULT 0;
CREATE INDEX local_nodes_file ON local_nodes (drive_id, file_id) WHERE file_id <> 0;
"#;

#[derive(Debug, Clone)]
pub struct RemoteRow {
    pub local_id: i64,
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
    pub hash: Option<String>,
    pub etag: Option<String>,
    pub deleted: bool,
    /// Carnet OneNote (paquet) : voir `RemoteItem::package`.
    pub package: bool,
    /// Date de modification, ISO 8601 telle que renvoyée par Graph.
    pub modified: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LocalRow {
    pub node_id: i64,
    pub parent_node: Option<i64>,
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
    pub mtime_ns: i64,
    pub file_id: u64,
    pub hash: Option<String>,
    pub present: bool,
    /// Garé sous un nom provisoire par le moteur.
    pub parked: bool,
}

#[derive(Debug, Clone)]
pub struct SyncedRow {
    pub remote_id: String,
    pub node_id: i64,
    pub parent_remote_id: Option<String>,
    pub name: String,
    pub is_folder: bool,
    pub hash: Option<String>,
    pub etag: Option<String>,
    pub local_size: u64,
    pub local_mtime_ns: i64,
}

/// Sépare le nom d'origine du suffixe d'une pierre tombale déplacée. Contient
/// « / », qu'aucun nom de fichier ne peut contenir.
const TOMBSTONE_MARK: &str = "/remplacé/";

/// Nom d'origine d'un nœud, sans l'éventuel suffixe de pierre tombale.
pub fn clean_name(name: &str) -> &str {
    name.split('/').next().unwrap_or(name)
}

const REMOTE_COLS: &str = "local_id, remote_id, remote_parent_id, name, is_folder, remote_size, remote_hash, remote_etag, remote_deleted, package, remote_modified";
const LOCAL_COLS: &str = "node_id, parent_node, name, is_folder, size, mtime_ns, hash, present, file_id, parked";
const SYNCED_COLS: &str = "remote_id, node_id, parent_remote_id, name, is_folder, hash, etag, local_size, local_mtime_ns";

fn remote_row(r: &Row<'_>) -> rusqlite::Result<RemoteRow> {
    Ok(RemoteRow {
        local_id: r.get(0)?,
        id: r.get(1)?,
        parent_id: r.get(2)?,
        name: r.get(3)?,
        is_folder: r.get(4)?,
        size: r.get::<_, i64>(5)? as u64,
        hash: r.get(6)?,
        etag: r.get(7)?,
        deleted: r.get(8)?,
        package: r.get(9)?,
        modified: r.get(10)?,
    })
}

fn local_row(r: &Row<'_>) -> rusqlite::Result<LocalRow> {
    Ok(LocalRow {
        node_id: r.get(0)?,
        parent_node: r.get(1)?,
        name: r.get(2)?,
        is_folder: r.get(3)?,
        size: r.get::<_, i64>(4)? as u64,
        mtime_ns: r.get(5)?,
        hash: r.get(6)?,
        present: r.get(7)?,
        file_id: r.get::<_, i64>(8)? as u64,
        parked: r.get(9)?,
    })
}

fn synced_row(r: &Row<'_>) -> rusqlite::Result<SyncedRow> {
    Ok(SyncedRow {
        remote_id: r.get(0)?,
        node_id: r.get(1)?,
        parent_remote_id: r.get(2)?,
        name: r.get(3)?,
        is_folder: r.get(4)?,
        hash: r.get(5)?,
        etag: r.get(6)?,
        local_size: r.get::<_, i64>(7)? as u64,
        local_mtime_ns: r.get(8)?,
    })
}

impl Store {
    /// Regroupe de nombreuses écritures dans une transaction (parcours du disque).
    pub fn begin(&self) -> Result<()> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    pub fn commit(&self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }

    // ----- Arbre distant -----

    /// Éléments distants à réconcilier, par pages : `after` est le `local_id` du dernier reçu.
    pub fn dirty_remote(&self, drive: i64, after: i64, limit: u32) -> Result<Vec<RemoteRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {REMOTE_COLS} FROM items
             WHERE drive_id = ?1 AND dirty = 1 AND local_id > ?2 ORDER BY local_id LIMIT ?3"
        ))?;
        let rows = st.query_map(params![drive, after, limit], remote_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Identifiant de la racine du drive (l'élément sans parent), si elle est connue.
    pub fn remote_root(&self, drive: i64) -> Result<Option<String>> {
        let mut st = self.conn.prepare_cached(
            "SELECT remote_id FROM items
             WHERE drive_id = ?1 AND remote_parent_id IS NULL AND remote_deleted = 0 LIMIT 1",
        )?;
        Ok(st.query_row([drive], |r| r.get(0)).optional()?)
    }

    // ----- Vues pour les intégrations système -----

    /// Numéro du dernier changement distant enregistré pour ce drive.
    pub fn change_anchor(&self, drive: i64) -> Result<i64> {
        Ok(self.conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| r.get(0))?)
    }

    /// Une page des enfants vivants d'un dossier distant, dans un ordre stable.
    pub fn remote_children_page(&self, drive: i64, parent_id: &str, after: i64, limit: u32) -> Result<Vec<RemoteRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {REMOTE_COLS} FROM items
             WHERE drive_id = ?1 AND remote_parent_id = ?2 AND remote_deleted = 0 AND local_id > ?3
             ORDER BY local_id LIMIT ?4"
        ))?;
        let rows = st.query_map(params![drive, parent_id, after, limit], remote_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Les éléments changés après `anchor`, du plus ancien au plus récent, avec
    /// le numéro de chacun. Un élément supprimé y figure avec `deleted`.
    pub fn remote_changes_since(&self, drive: i64, anchor: i64, limit: u32) -> Result<Vec<(i64, RemoteRow)>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT change_seq, {REMOTE_COLS} FROM items
             WHERE drive_id = ?1 AND change_seq > ?2 ORDER BY change_seq LIMIT ?3"
        ))?;
        let rows = st.query_map(params![drive, anchor, limit], |r| {
            Ok((
                r.get(0)?,
                RemoteRow {
                    local_id: r.get(1)?,
                    id: r.get(2)?,
                    parent_id: r.get(3)?,
                    name: r.get(4)?,
                    is_folder: r.get(5)?,
                    size: r.get::<_, i64>(6)? as u64,
                    hash: r.get(7)?,
                    etag: r.get(8)?,
                    deleted: r.get(9)?,
                    package: r.get(10)?,
                    modified: r.get(11)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn remote_is_dirty(&self, drive: i64, id: &str) -> Result<bool> {
        let mut st = self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM items WHERE drive_id = ?1 AND remote_id = ?2 AND dirty = 1)",
        )?;
        Ok(st.query_row(params![drive, id], |r| r.get(0))?)
    }

    pub fn remote_get(&self, drive: i64, id: &str) -> Result<Option<RemoteRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {REMOTE_COLS} FROM items WHERE drive_id = ?1 AND remote_id = ?2"
        ))?;
        Ok(st.query_row(params![drive, id], remote_row).optional()?)
    }

    /// Enfant vivant d'un dossier distant, par nom (insensible à la casse ASCII, comme OneDrive).
    pub fn remote_child(&self, drive: i64, parent_id: &str, name: &str) -> Result<Option<RemoteRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {REMOTE_COLS} FROM items
             WHERE drive_id = ?1 AND remote_parent_id = ?2 AND name = ?3 COLLATE NOCASE
               AND remote_deleted = 0 LIMIT 1"
        ))?;
        Ok(st.query_row(params![drive, parent_id, name], remote_row).optional()?)
    }

    pub fn remote_has_live_children(&self, drive: i64, parent_id: &str) -> Result<bool> {
        let mut st = self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM items
             WHERE drive_id = ?1 AND remote_parent_id = ?2 AND remote_deleted = 0)",
        )?;
        Ok(st.query_row(params![drive, parent_id], |r| r.get(0))?)
    }

    /// Marque supprimés les enfants directs encore vivants d'un dossier supprimé :
    /// selon le type de compte, delta ne signale pas toujours chaque descendant.
    pub fn remote_cascade_delete(&self, drive: i64, parent_id: &str) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE items SET remote_deleted = 1, dirty = 1
             WHERE drive_id = ?1 AND remote_parent_id = ?2 AND remote_deleted = 0",
            params![drive, parent_id],
        )?)
    }

    /// Enregistre l'état d'un élément que nous venons nous-mêmes d'écrire côté serveur.
    pub fn remote_put(&self, drive: i64, it: &RemoteItem) -> Result<()> {
        self.conn.execute(
            "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size,
                                remote_etag, remote_ctag, remote_hash, remote_modified, package, remote_deleted, dirty)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, 0)
             ON CONFLICT (drive_id, remote_id) DO UPDATE SET
                remote_parent_id = excluded.remote_parent_id, name = excluded.name,
                is_folder = excluded.is_folder, remote_size = excluded.remote_size,
                remote_etag = excluded.remote_etag, remote_ctag = excluded.remote_ctag,
                remote_hash = excluded.remote_hash, remote_modified = excluded.remote_modified,
                package = excluded.package,
                remote_deleted = 0, dirty = 0",
            params![drive, it.id, it.parent_id, it.name, it.is_folder, it.size as i64, it.etag, it.ctag, it.quick_xor_hash, it.modified, it.package],
        )?;
        Ok(())
    }

    fn next_change_seq(&self, drive: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "UPDATE drives SET change_seq = change_seq + 1 WHERE drive_id = ?1 RETURNING change_seq",
            [drive],
            |r| r.get(0),
        )?)
    }

    /// Comme `remote_put`, et l'inscrit en plus parmi les changements : les
    /// intégrations système (Finder) le verront au prochain « quoi de neuf ? ».
    pub fn remote_record_write(&self, drive: i64, it: &RemoteItem) -> Result<()> {
        let seq = self.next_change_seq(drive)?;
        self.remote_put(drive, it)?;
        self.conn.execute(
            "UPDATE items SET change_seq = ?3 WHERE drive_id = ?1 AND remote_id = ?2",
            params![drive, it.id, seq],
        )?;
        Ok(())
    }

    /// Marque supprimés un élément que nous venons de supprimer côté serveur et
    /// toute sa descendance, et les inscrit parmi les changements.
    pub fn remote_record_delete(&self, drive: i64, id: &str) -> Result<usize> {
        let seq = self.next_change_seq(drive)?;
        Ok(self.conn.execute(
            "WITH RECURSIVE sub(rid) AS (
                 SELECT ?2
                 UNION ALL
                 SELECT i.remote_id FROM items i JOIN sub ON i.remote_parent_id = sub.rid
                 WHERE i.drive_id = ?1 AND i.remote_deleted = 0
             )
             UPDATE items SET remote_deleted = 1, dirty = 0, change_seq = ?3
             WHERE drive_id = ?1 AND remote_deleted = 0 AND remote_id IN (SELECT rid FROM sub)",
            params![drive, id, seq],
        )?)
    }

    /// Inscrit un dossier et toute sa descendance parmi les changements, sans rien
    /// modifier d'autre : pour que le système relise leurs droits.
    pub fn remote_touch_subtree(&self, drive: i64, id: &str) -> Result<usize> {
        let seq = self.next_change_seq(drive)?;
        Ok(self.conn.execute(
            "WITH RECURSIVE sub(rid) AS (
                 SELECT ?2
                 UNION ALL
                 SELECT i.remote_id FROM items i JOIN sub ON i.remote_parent_id = sub.rid
                 WHERE i.drive_id = ?1 AND i.remote_deleted = 0
             )
             UPDATE items SET change_seq = ?3
             WHERE drive_id = ?1 AND remote_deleted = 0 AND remote_id IN (SELECT rid FROM sub)",
            params![drive, id, seq],
        )?)
    }

    pub fn remote_set_dirty(&self, drive: i64, id: &str, dirty: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE items SET dirty = ?3 WHERE drive_id = ?1 AND remote_id = ?2",
            params![drive, id, dirty],
        )?;
        Ok(())
    }

    pub fn remote_forget(&self, drive: i64, id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM items WHERE drive_id = ?1 AND remote_id = ?2", params![drive, id])?;
        Ok(())
    }

    // ----- Arbre local -----

    pub fn local_root(&self, drive: i64) -> Result<i64> {
        let existing: Option<i64> = self
            .conn
            .query_row(
                "SELECT node_id FROM local_nodes WHERE drive_id = ?1 AND parent_node IS NULL",
                [drive],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return Ok(id);
        }
        self.conn.execute(
            "INSERT INTO local_nodes (drive_id, parent_node, name, is_folder, dirty) VALUES (?1, NULL, '', 1, 0)",
            [drive],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn next_scan_id(&self, drive: i64) -> Result<i64> {
        self.conn.execute("UPDATE drives SET scan_id = scan_id + 1 WHERE drive_id = ?1", [drive])?;
        Ok(self.conn.query_row("SELECT scan_id FROM drives WHERE drive_id = ?1", [drive], |r| r.get(0))?)
    }

    /// Note ce que le parcours du disque a vu. Un élément nouveau, réapparu ou
    /// dont la taille ou la date a changé devient « sale » et perd son hash.
    #[allow(clippy::too_many_arguments)]
    pub fn local_seen(
        &self,
        drive: i64,
        parent: i64,
        name: &str,
        is_folder: bool,
        size: u64,
        mtime_ns: i64,
        file_id: u64,
        scan: i64,
    ) -> Result<i64> {
        let existing = self.local_child(drive, parent, name)?;
        match existing {
            Some(l) if l.is_folder != is_folder => {
                // Un fichier remplacé par un dossier du même nom (ou l'inverse) est un
                // autre élément : l'ancien devient une pierre tombale, rangée sous un
                // nom impossible sur disque pour libérer la place. Il reste « présent »
                // jusqu'à la fin du parcours : s'il a seulement été renommé, le parcours
                // le retrouvera ailleurs grâce à son identifiant de fichier.
                self.conn.execute(
                    "UPDATE local_nodes SET name = name || ?2 || node_id, dirty = 1 WHERE node_id = ?1",
                    params![l.node_id, TOMBSTONE_MARK],
                )?;
                self.local_seen(drive, parent, name, is_folder, size, mtime_ns, file_id, scan)
            }
            Some(l) => {
                let same = l.present
                    && (is_folder || (l.size == size && l.mtime_ns == mtime_ns && l.file_id == file_id));
                if same {
                    self.conn.prepare_cached("UPDATE local_nodes SET seen_scan = ?2 WHERE node_id = ?1")?
                        .execute(params![l.node_id, scan])?;
                } else {
                    self.conn.prepare_cached(
                        "UPDATE local_nodes SET is_folder = ?2, size = ?3, mtime_ns = ?4, hash = NULL,
                                present = 1, dirty = 1, seen_scan = ?5, file_id = ?6 WHERE node_id = ?1",
                    )?
                    .execute(params![l.node_id, is_folder, size as i64, mtime_ns, scan, file_id as i64])?;
                }
                Ok(l.node_id)
            }
            None => {
                self.conn.prepare_cached(
                    "INSERT INTO local_nodes (drive_id, parent_node, name, is_folder, size, mtime_ns, present, dirty,
                                              seen_scan, file_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 1, ?7, ?8)",
                )?
                .execute(params![drive, parent, name, is_folder, size as i64, mtime_ns, scan, file_id as i64])?;
                Ok(self.conn.last_insert_rowid())
            }
        }
    }

    /// Le parcours n'a pas pu lire ce dossier : ce nœud et tous ses descendants
    /// sont tenus pour vus, donc gardés tels qu'on les connaissait.
    pub fn local_keep_subtree(&self, drive: i64, node: i64, scan: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "WITH RECURSIVE sub(id) AS (
                 SELECT ?2
                 UNION ALL
                 SELECT n.node_id FROM local_nodes n JOIN sub ON n.drive_id = ?1 AND n.parent_node = sub.id
             )
             UPDATE local_nodes SET seen_scan = ?3 WHERE present = 1 AND node_id IN (SELECT id FROM sub)",
            params![drive, node, scan],
        )?)
    }

    /// Fin de parcours : tout ce qui n'a pas été vu a disparu du disque.
    pub fn local_finish_scan(&self, drive: i64, scan: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE local_nodes SET present = 0, dirty = 1
             WHERE drive_id = ?1 AND present = 1 AND seen_scan <> ?2 AND parent_node IS NOT NULL",
            params![drive, scan],
        )?)
    }

    pub fn dirty_local(&self, drive: i64, after: i64, limit: u32) -> Result<Vec<LocalRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {LOCAL_COLS} FROM local_nodes
             WHERE drive_id = ?1 AND dirty = 1 AND node_id > ?2 ORDER BY node_id LIMIT ?3"
        ))?;
        let rows = st.query_map(params![drive, after, limit], local_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn local_get(&self, node: i64) -> Result<Option<LocalRow>> {
        let mut st = self
            .conn
            .prepare_cached(&format!("SELECT {LOCAL_COLS} FROM local_nodes WHERE node_id = ?1"))?;
        Ok(st.query_row([node], local_row).optional()?)
    }

    /// Enfant d'un dossier local par nom exact, pierres tombales comprises.
    pub fn local_child(&self, drive: i64, parent: i64, name: &str) -> Result<Option<LocalRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {LOCAL_COLS} FROM local_nodes WHERE drive_id = ?1 AND parent_node = ?2 AND name = ?3"
        ))?;
        Ok(st.query_row(params![drive, parent, name], local_row).optional()?)
    }

    pub fn local_has_present_children(&self, node: i64) -> Result<bool> {
        let mut st = self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM local_nodes WHERE parent_node = ?1 AND present = 1)",
        )?;
        Ok(st.query_row([node], |r| r.get(0))?)
    }

    /// Vrai s'il reste des nœuds sous celui-ci, pierres tombales comprises.
    pub fn local_has_children(&self, node: i64) -> Result<bool> {
        let mut st = self
            .conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM local_nodes WHERE parent_node = ?1)")?;
        Ok(st.query_row([node], |r| r.get(0))?)
    }

    /// Enregistre un élément que nous venons nous-mêmes d'écrire sur le disque.
    #[allow(clippy::too_many_arguments)]
    pub fn local_insert(
        &self,
        drive: i64,
        parent: i64,
        name: &str,
        is_folder: bool,
        size: u64,
        mtime_ns: i64,
        file_id: u64,
        hash: Option<&str>,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO local_nodes (drive_id, parent_node, name, is_folder, size, mtime_ns, hash, present, dirty,
                                      seen_scan, file_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, 0, (SELECT scan_id FROM drives WHERE drive_id = ?1), ?8)",
            params![drive, parent, name, is_folder, size as i64, mtime_ns, hash, file_id as i64],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn local_set_stat(&self, node: i64, size: u64, mtime_ns: i64, file_id: u64, hash: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE local_nodes SET size = ?2, mtime_ns = ?3, hash = ?4, file_id = ?5 WHERE node_id = ?1",
            params![node, size as i64, mtime_ns, hash, file_id as i64],
        )?;
        Ok(())
    }

    pub fn local_set_hash(&self, node: i64, hash: &str) -> Result<()> {
        self.conn.execute("UPDATE local_nodes SET hash = ?2 WHERE node_id = ?1", params![node, hash])?;
        Ok(())
    }

    /// Change la place d'un nœud. `parked` indique un nom provisoire choisi par le moteur.
    pub fn local_move(&self, node: i64, new_parent: i64, new_name: &str, parked: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE local_nodes SET parent_node = ?2, name = ?3, parked = ?4 WHERE node_id = ?1",
            params![node, new_parent, new_name, parked],
        )?;
        Ok(())
    }

    /// Nœuds présents portant cet identifiant de fichier et pas encore revus par
    /// le parcours en cours : les candidats à « c'est le même, renommé ».
    // « file_id <> 0 » est répété dans la requête pour que SQLite puisse utiliser
    // l'index partiel local_nodes_file ; sans lui, chaque appel relisait toute la table.
    pub fn local_rename_candidates(&self, drive: i64, file_id: u64, is_folder: bool, scan: i64) -> Result<Vec<LocalRow>> {
        if file_id == 0 {
            return Ok(Vec::new());
        }
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {LOCAL_COLS} FROM local_nodes
             WHERE drive_id = ?1 AND file_id = ?2 AND file_id <> 0 AND is_folder = ?3 AND present = 1
               AND seen_scan <> ?4 AND parent_node IS NOT NULL"
        ))?;
        let rows = st.query_map(params![drive, file_id as i64, is_folder, scan], local_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Le parcours a reconnu ce nœud à une nouvelle place : même élément, renommé ou déplacé.
    pub fn local_renamed(&self, node: i64, new_parent: i64, new_name: &str, mtime_ns: i64, scan: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE local_nodes SET parent_node = ?2, name = ?3, mtime_ns = ?4, parked = 0, dirty = 1, seen_scan = ?5
             WHERE node_id = ?1",
            params![node, new_parent, new_name, mtime_ns, scan],
        )?;
        Ok(())
    }

    /// Un dossier supprimé localement que nous venons de recréer sur le disque.
    pub fn local_revive(&self, node: i64) -> Result<()> {
        self.conn.execute("UPDATE local_nodes SET present = 1 WHERE node_id = ?1", [node])?;
        Ok(())
    }

    /// Un élément que nous venons nous-mêmes de retirer du disque.
    pub fn local_mark_absent(&self, node: i64) -> Result<()> {
        self.conn.execute("UPDATE local_nodes SET present = 0, dirty = 1 WHERE node_id = ?1", [node])?;
        Ok(())
    }

    pub fn local_set_dirty(&self, node: i64, dirty: bool) -> Result<()> {
        self.conn.execute("UPDATE local_nodes SET dirty = ?2 WHERE node_id = ?1", params![node, dirty])?;
        Ok(())
    }

    /// Oublie un nœud local (et, par cascade, ses descendants et leurs liens).
    pub fn local_forget(&self, node: i64) -> Result<()> {
        self.conn.execute("DELETE FROM local_nodes WHERE node_id = ?1", [node])?;
        Ok(())
    }

    /// Composants du chemin relatif d'un nœud, de la racine vers lui.
    pub fn local_path(&self, node: i64) -> Result<Vec<String>> {
        let mut parts = Vec::new();
        let mut cur = Some(node);
        let mut st = self.conn.prepare_cached("SELECT parent_node, name FROM local_nodes WHERE node_id = ?1")?;
        for _ in 0..4096 {
            let Some(id) = cur else { break };
            let row: Option<(Option<i64>, String)> =
                st.query_row([id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            match row {
                Some((Some(parent), name)) => {
                    parts.push(clean_name(&name).to_owned());
                    cur = Some(parent);
                }
                _ => break, // racine ou nœud inconnu
            }
        }
        parts.reverse();
        Ok(parts)
    }

    // ----- Arbre synchronisé -----

    pub fn synced_by_remote(&self, drive: i64, remote_id: &str) -> Result<Option<SyncedRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {SYNCED_COLS} FROM synced WHERE drive_id = ?1 AND remote_id = ?2"
        ))?;
        Ok(st.query_row(params![drive, remote_id], synced_row).optional()?)
    }

    pub fn synced_by_node(&self, node: i64) -> Result<Option<SyncedRow>> {
        let mut st = self
            .conn
            .prepare_cached(&format!("SELECT {SYNCED_COLS} FROM synced WHERE node_id = ?1"))?;
        Ok(st.query_row([node], synced_row).optional()?)
    }

    pub fn synced_put(&self, drive: i64, s: &SyncedRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO synced (drive_id, remote_id, node_id, parent_remote_id, name, is_folder, hash, etag,
                                 local_size, local_mtime_ns)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (drive_id, remote_id) DO UPDATE SET
                node_id = excluded.node_id, parent_remote_id = excluded.parent_remote_id,
                name = excluded.name, is_folder = excluded.is_folder, hash = excluded.hash,
                etag = excluded.etag, local_size = excluded.local_size,
                local_mtime_ns = excluded.local_mtime_ns",
            params![drive, s.remote_id, s.node_id, s.parent_remote_id, s.name, s.is_folder, s.hash, s.etag, s.local_size as i64, s.local_mtime_ns],
        )?;
        Ok(())
    }

    pub fn synced_forget(&self, drive: i64, remote_id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM synced WHERE drive_id = ?1 AND remote_id = ?2", params![drive, remote_id])?;
        Ok(())
    }

    pub fn synced_count(&self, drive: i64) -> Result<u64> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM synced WHERE drive_id = ?1", [drive], |r| r.get::<_, i64>(0))? as u64)
    }
}
