//! The SQLite cache, the durable outbox and the local-change bookkeeping.
//!
//! Every read the interface performs and every change it makes goes through
//! here: a mutation writes the new local state and its queued synchronization
//! operation in one transaction, so a failure can never leave one without the
//! other. Remote refreshes must not overwrite entities with pending local
//! changes, which the `preserve_pending_*` helpers enforce.
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs,
    ops::Deref,
    path::PathBuf,
    rc::Rc,
    sync::Mutex,
};

use anyhow::{Context, Result, bail};
use chrono::Local;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use crate::model::{
    Due, Filter, INBOX_LOCAL_ID, NavId, NavRow, Operation, OutboxEntry, PROJECT_SPACE_COUNT,
    Project, RemoteCollaborator, RemoteCollaboratorState, RemoteFilter, RemoteLabel, RemoteProject,
    RemoteTask, Task, TaskOrder, TaskTitle,
};

#[path = "store_diagnostics.rs"]
mod diagnostics;
#[path = "store_ordering.rs"]
mod order_storage;
use crate::ordering::{OrderScope, Placement};
pub use diagnostics::{OUTBOX_PAGE_SIZE, OutboxPage};

// Positional column list every task query selects, in the order `row_to_task`
// reads it. `TASK_COLUMNS_T` is the same list for queries that alias `tasks` as
// `t` to join another table.
const TASK_COLUMNS: &str = "id,project_id,content,description,labels_json,due_json,priority,\
                            child_order,checked,parent_id,assignee_name,section_id,responsible_uid";
const TASK_COLUMNS_T: &str = "t.id,t.project_id,t.content,t.description,t.labels_json,t.due_json,\
                              t.priority,t.child_order,t.checked,t.parent_id,t.assignee_name,\
                              t.section_id,t.responsible_uid";

/// Stands in for a project a task references but the cache no longer holds.
pub(crate) const UNKNOWN_PROJECT: &str = "Unknown project";

// Shared by claiming and auxiliary yield checks. Rejected operations and their
// blocked dependants must not prevent unrelated cached views from refreshing.
const READY_OUTBOX: &str = "o.error IS NULL AND NOT EXISTS (
    SELECT 1 FROM outbox blocked WHERE blocked.error IS NOT NULL
    AND (blocked.entity_id=o.entity_id OR instr(o.payload,json_quote(blocked.entity_id))>0))
    AND NOT EXISTS (
    SELECT 1 FROM outbox creation WHERE creation.entity_id=o.entity_id
    AND o.entity_id LIKE 'local:%' AND creation.seq<>o.seq
    AND json_extract(creation.payload,'$.kind') IN ('quick_add','add_project','add_filter')
    AND json_extract(o.payload,'$.kind') NOT IN ('quick_add','add_project','add_filter'))
    AND NOT EXISTS (
    SELECT 1 FROM json_tree(o.payload) reference JOIN outbox creation ON creation.entity_id=reference.value
    WHERE reference.key IN ('id','parent_id','project_id') AND reference.type='text'
    AND reference.value LIKE 'local:%' AND creation.seq<>o.seq
    AND json_extract(creation.payload,'$.kind') IN ('quick_add','add_project','add_filter'))";

// SQLite's unix VFS takes its process-global `unixBigLock` and a per-inode
// lock in opposite orders when a connection is opened (`unixOpen` ->
// `findReusableFd`) and when one is closed (`sqlite3WalClose` -> `unixLock`).
// An open overlapping a close on the same database therefore deadlocks both
// threads for good, with no way out but killing the process. Serializing the
// two sequences removes that interleaving; reusing connections makes both
// rare enough that this gate is effectively never contended.
static CONNECTION_GATE: Mutex<()> = Mutex::new(());

fn connection_gate() -> std::sync::MutexGuard<'static, ()> {
    CONNECTION_GATE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

thread_local! {
    /// One reusable connection per database per thread. Connections are never
    /// shared between threads, so no two statements can run on one at once.
    static CONNECTIONS: RefCell<HashMap<PathBuf, Rc<GatedConnection>>> =
        RefCell::new(HashMap::new());
}

/// Closes its connection under the gate, including when a thread exits and
/// drops this thread's cache.
struct GatedConnection(Option<Connection>);

impl Deref for GatedConnection {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.0
            .as_ref()
            .expect("connection is taken only while dropping it")
    }
}

impl Drop for GatedConnection {
    fn drop(&mut self) {
        let _gate = connection_gate();
        drop(self.0.take());
    }
}

/// A connection borrowed from this thread's cache. Dropping it returns the
/// connection to the cache instead of closing it.
struct StoreConnection(Rc<GatedConnection>);

impl Deref for StoreConnection {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.0
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskViewPreferences {
    pub group_by_label: bool,
}

impl Default for TaskViewPreferences {
    fn default() -> Self {
        Self {
            group_by_label: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskAddPosition {
    Natural,
    Top,
    Bottom,
}

impl Store {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("create data directory {}", parent.display()))?;
        }
        let store = Self { path };
        store.initialize()?;
        Ok(store)
    }

    /// Returns this thread's connection for the database, opening one on first
    /// use. A nested call made while the cached connection is still borrowed
    /// gets its own connection, so it never joins an outer transaction.
    fn connect(&self) -> Result<StoreConnection> {
        let cached = CONNECTIONS
            .try_with(|connections| {
                connections
                    .borrow()
                    .get(&self.path)
                    // A second strong reference means an outer call still holds it.
                    .filter(|connection| Rc::strong_count(connection) == 1)
                    .map(Rc::clone)
            })
            .ok()
            .flatten();
        if let Some(connection) = cached {
            return Ok(StoreConnection(connection));
        }
        let connection = Rc::new(GatedConnection(Some(self.open_connection()?)));
        // A cache that is already gone leaves the connection owned by the
        // returned handle, which simply closes it again when the call ends.
        let _ = CONNECTIONS.try_with(|connections| {
            connections
                .borrow_mut()
                .insert(self.path.clone(), Rc::clone(&connection))
        });
        Ok(StoreConnection(connection))
    }

    fn open_connection(&self) -> Result<Connection> {
        let _gate = connection_gate();
        let conn = Connection::open(&self.path)
            .with_context(|| format!("open database {}", self.path.display()))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // WAL readers remain available during a pull. Bound writer contention
        // as well, so a local command reports a retryable error rather than
        // freezing input for several seconds behind a background transaction.
        conn.busy_timeout(std::time::Duration::from_millis(100))?;
        // Attach the write-ahead log and its shared-memory index while the gate
        // is still held, so the complete open sequence stays serialized against
        // another thread closing a connection.
        conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;
        Ok(conn)
    }

    fn initialize(&self) -> Result<()> {
        let conn = self.connect()?;
        let previous_schema_version: i64 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        // Journal mode persists in the database; setting it once avoids a
        // locking pragma on every short-lived read connection.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS projects (
               id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT,
               child_order INTEGER NOT NULL DEFAULT 0, workspace_id TEXT,
               is_inbox INTEGER NOT NULL DEFAULT 0, is_shared INTEGER NOT NULL DEFAULT 0,
               can_assign INTEGER NOT NULL DEFAULT 0, space_override INTEGER,
               is_hidden INTEGER NOT NULL DEFAULT 0,
               deleted INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS tasks (
               id TEXT PRIMARY KEY, project_id TEXT NOT NULL, content TEXT NOT NULL,
               description TEXT NOT NULL DEFAULT '', labels_json TEXT NOT NULL DEFAULT '[]',
               due_json TEXT, priority INTEGER NOT NULL DEFAULT 1,
               child_order INTEGER NOT NULL DEFAULT 0, checked INTEGER NOT NULL DEFAULT 0,
               deleted INTEGER NOT NULL DEFAULT 0, parent_id TEXT,
               responsible_uid TEXT, assignee_name TEXT
             );
             CREATE TABLE IF NOT EXISTS collaborators (
               id TEXT PRIMARY KEY, full_name TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS project_collaborators (
               project_id TEXT NOT NULL, user_id TEXT NOT NULL,
               PRIMARY KEY(project_id,user_id)
             );
             CREATE TABLE IF NOT EXISTS labels (
               id TEXT PRIMARY KEY, name TEXT NOT NULL, item_order INTEGER NOT NULL DEFAULT 0,
               deleted INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS filters (
               id TEXT PRIMARY KEY, name TEXT NOT NULL, query TEXT NOT NULL,
               item_order INTEGER NOT NULL DEFAULT 0, is_favorite INTEGER NOT NULL DEFAULT 0,
               workspace_id TEXT, is_frozen INTEGER NOT NULL DEFAULT 0,
               deleted INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS filter_tasks (
               filter_id TEXT NOT NULL, task_id TEXT NOT NULL,
               PRIMARY KEY(filter_id, task_id)
             );
             CREATE TABLE IF NOT EXISTS outbox (
               seq INTEGER PRIMARY KEY AUTOINCREMENT, uuid TEXT NOT NULL UNIQUE,
               entity_id TEXT NOT NULL, payload TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS task_id_aliases (
               old_id TEXT PRIMARY KEY, new_id TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS filter_id_aliases (
               old_id TEXT PRIMARY KEY, new_id TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS project_id_aliases (
               old_id TEXT PRIMARY KEY, new_id TEXT NOT NULL
             );
              CREATE TABLE IF NOT EXISTS hidden_navigation (
               kind TEXT NOT NULL, id TEXT NOT NULL,
                PRIMARY KEY(kind, id)
              );
              CREATE TABLE IF NOT EXISTS view_preferences (
                kind TEXT NOT NULL, id TEXT NOT NULL,
                show_completed INTEGER NOT NULL CHECK(show_completed IN (0,1)),
                sort_alphabetically INTEGER NOT NULL DEFAULT 0 CHECK(sort_alphabetically IN (0,1)),
                PRIMARY KEY(kind,id)
              );
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             COMMIT;",
        )?;

        // CREATE TABLE IF NOT EXISTS does not add columns to databases made by
        // earlier versions. Add every current column before creating indexes
        // or running queries that refer to it.
        ensure_column(&conn, "projects", "parent_id", "TEXT")?;
        if ensure_column(
            &conn,
            "projects",
            "child_order",
            "INTEGER NOT NULL DEFAULT 0",
        )? {
            copy_legacy_column(&conn, "projects", "child_order", "position")?;
        }
        ensure_column(&conn, "projects", "workspace_id", "TEXT")?;
        ensure_column(&conn, "projects", "is_inbox", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_column(&conn, "projects", "is_shared", "INTEGER NOT NULL DEFAULT 0")?;
        if ensure_column(
            &conn,
            "projects",
            "can_assign",
            "INTEGER NOT NULL DEFAULT 0",
        )? {
            copy_legacy_column(&conn, "projects", "can_assign", "can_assign_tasks")?;
        }
        if ensure_column(&conn, "projects", "space_override", "INTEGER")? {
            migrate_legacy_spaces(&conn)?;
        }
        ensure_column(&conn, "projects", "is_hidden", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_column(&conn, "projects", "deleted", "INTEGER NOT NULL DEFAULT 0")?;

        ensure_column(&conn, "tasks", "description", "TEXT NOT NULL DEFAULT ''")?;
        ensure_column(&conn, "tasks", "parent_id", "TEXT")?;
        if ensure_column(&conn, "tasks", "labels_json", "TEXT NOT NULL DEFAULT '[]'")? {
            copy_legacy_column(&conn, "tasks", "labels_json", "labels")?;
        }
        if ensure_column(&conn, "tasks", "due_json", "TEXT")? && has_column(&conn, "tasks", "due")?
        {
            conn.execute(
                "UPDATE tasks SET due_json=json_object(
                   'string',due,'date',NULL,'datetime',NULL,'timezone',NULL,
                   'is_recurring',json('false')
                 ) WHERE due IS NOT NULL AND trim(due)<>''",
                [],
            )?;
        }
        ensure_column(&conn, "tasks", "priority", "INTEGER NOT NULL DEFAULT 1")?;
        if ensure_column(&conn, "tasks", "child_order", "INTEGER NOT NULL DEFAULT 0")? {
            copy_legacy_column(&conn, "tasks", "child_order", "position")?;
        }
        if ensure_column(&conn, "tasks", "checked", "INTEGER NOT NULL DEFAULT 0")? {
            copy_legacy_column(&conn, "tasks", "checked", "completed")?;
        }
        ensure_column(&conn, "tasks", "deleted", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_column(&conn, "tasks", "responsible_uid", "TEXT")?;
        ensure_column(&conn, "tasks", "assignee_name", "TEXT")?;

        if ensure_column(&conn, "filters", "item_order", "INTEGER NOT NULL DEFAULT 0")? {
            copy_legacy_column(&conn, "filters", "item_order", "position")?;
        }
        if ensure_column(
            &conn,
            "filters",
            "is_favorite",
            "INTEGER NOT NULL DEFAULT 0",
        )? {
            // The legacy cache contained favorite filters only.
            conn.execute("UPDATE filters SET is_favorite=1", [])?;
        }
        ensure_column(&conn, "filters", "deleted", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_column(&conn, "filters", "workspace_id", "TEXT")?;
        ensure_column(&conn, "filters", "is_frozen", "INTEGER NOT NULL DEFAULT 0")?;
        // Once an operation may have reached Todoist its UUID and payload are
        // immutable. Checkpoints survive crashes between compound HTTP steps.
        ensure_column(&conn, "outbox", "claimed", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_column(
            &conn,
            "outbox",
            "checkpoint",
            "TEXT NOT NULL DEFAULT 'null'",
        )?;
        ensure_column(&conn, "outbox", "error", "TEXT")?;
        ensure_column(
            &conn,
            "view_preferences",
            "sort_alphabetically",
            "INTEGER NOT NULL DEFAULT 0 CHECK(sort_alphabetically IN (0,1))",
        )?;
        ensure_column(
            &conn,
            "task_id_aliases",
            "rewrite_pending",
            "INTEGER NOT NULL DEFAULT 1",
        )?;
        order_storage::initialize(&conn, previous_schema_version)?;

        conn.execute_batch(
            "BEGIN;
             UPDATE projects SET is_inbox=0
             WHERE is_inbox=1 AND id NOT IN (
               SELECT id FROM projects WHERE is_inbox=1
               ORDER BY CASE WHEN lower(name)='inbox' THEN 0 ELSE 1 END, child_order, id LIMIT 1
             );
             CREATE UNIQUE INDEX IF NOT EXISTS one_visible_inbox
               ON projects(is_inbox) WHERE is_inbox = 1 AND deleted = 0;
             CREATE INDEX IF NOT EXISTS tasks_project_order
               ON tasks(project_id, checked, deleted, child_order);
             CREATE INDEX IF NOT EXISTS filter_tasks_filter ON filter_tasks(filter_id);
             CREATE INDEX IF NOT EXISTS outbox_entity ON outbox(entity_id);
             INSERT OR IGNORE INTO projects(id, name, is_inbox) VALUES('inbox', 'Inbox', 1);
              COMMIT;",
        )?;
        let tx = conn.unchecked_transaction()?;
        if previous_schema_version < 11 {
            // A global flag does not identify which project the user enabled.
            // Start unconfigured views hidden rather than spreading it to all.
            tx.execute("DELETE FROM meta WHERE key='task_view_show_completed'", [])?;
        }
        if previous_schema_version < 12 {
            // Likewise, the old global alphabetical flag cannot identify which
            // projects were sorted. Default every view to Todoist order.
            tx.execute(
                "DELETE FROM meta WHERE key='task_view_sort_alphabetically'",
                [],
            )?;
        }
        tx.pragma_update(None, "user_version", 13)?;
        tx.commit()?;
        if previous_schema_version < 13 {
            // Backfill project collaborator membership for the offline assignee
            // picker, without changing cached tasks or queued operations.
            conn.execute("UPDATE meta SET value='*' WHERE key='sync_token'", [])?;
        }
        compact_pending_due_updates(&conn)?;
        repair_outbox_task_aliases(&conn)?;
        Ok(())
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        let conn = self.connect()?;
        projects_from(&conn)
    }

    pub fn favorite_filters(&self) -> Result<Vec<Filter>> {
        let conn = self.connect()?;
        favorite_filters_from(&conn)
    }

    pub fn filters(&self) -> Result<Vec<Filter>> {
        let conn = self.connect()?;
        filters_from(&conn, false)
    }

    pub fn filter(&self, id: &str) -> Result<Option<Filter>> {
        let conn = self.connect()?;
        let resolved = resolve_filter_id_from(&conn, id)?.unwrap_or_else(|| id.to_owned());
        filter_from(&conn, &resolved)
    }

    pub fn labels(&self) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT name FROM labels WHERE deleted=0 ORDER BY item_order, lower(name), id",
        )?;
        let mut labels = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        let mut seen = HashSet::new();
        labels.retain(|label| seen.insert(label.to_lowercase()));

        // Todoist does not return shared labels in the label sync resource;
        // they are represented only by names on active tasks.
        let mut stmt = conn.prepare(
            "SELECT labels_json FROM tasks WHERE checked=0 AND deleted=0 ORDER BY child_order,id",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut shared = Vec::new();
        for row in rows {
            for label in serde_json::from_str::<Vec<String>>(&row?)? {
                if seen.insert(label.to_lowercase()) {
                    shared.push(label);
                }
            }
        }
        shared.sort_by_key(|label| label.to_lowercase());
        labels.extend(shared);
        Ok(labels)
    }

    /// Todoist's label order as a rank per lowercased label name. Label group
    /// headings follow it. Shared labels, which Todoist returns only as names
    /// on tasks, have no rank and therefore follow the ordered groups.
    pub fn label_order(&self) -> Result<HashMap<String, usize>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT name FROM labels WHERE deleted=0 ORDER BY item_order, lower(name), id",
        )?;
        let names = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut order = HashMap::new();
        for name in names {
            let rank = order.len();
            order.entry(name?.to_lowercase()).or_insert(rank);
        }
        Ok(order)
    }

    pub fn nav_rows(&self, show_hidden: bool) -> Result<Vec<NavRow>> {
        let conn = self.connect()?;
        let projects = projects_from(&conn)?;
        let project_spaces = project_display_spaces(&projects);
        let filters = favorite_filters_from(&conn)?;
        let mut project_counts = HashMap::<String, usize>::new();
        {
            let mut stmt = conn.prepare("SELECT project_id,COUNT(*) FROM tasks WHERE checked=0 AND deleted=0 GROUP BY project_id")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
            })?;
            for row in rows {
                let (id, count) = row?;
                project_counts.insert(id, count);
            }
        }
        let mut filter_counts = HashMap::<String, usize>::new();
        {
            let mut stmt = conn.prepare(
                "SELECT ft.filter_id,COUNT(*) FROM filter_tasks ft JOIN tasks t ON t.id=ft.task_id
                 WHERE t.checked=0 AND t.deleted=0 GROUP BY ft.filter_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
            })?;
            for row in rows {
                let (id, count) = row?;
                filter_counts.insert(id, count);
            }
        }
        let (today_count, upcoming_count) = {
            let today = Local::now().date_naive();
            let mut today_count = 0;
            let mut upcoming_count = 0;
            let mut stmt = conn.prepare(
                "SELECT due_json FROM tasks
                 WHERE checked=0 AND deleted=0 AND due_json IS NOT NULL",
            )?;
            let due_values = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for due_json in due_values {
                let Some(date) = serde_json::from_str::<Due>(&due_json?)
                    .ok()
                    .and_then(|due| due.concrete_date())
                else {
                    continue;
                };
                today_count += usize::from(date <= today);
                upcoming_count +=
                    usize::from(date >= today && date <= today + chrono::Duration::days(6));
            }
            (today_count, upcoming_count)
        };
        let hidden_navigation = {
            let mut stmt = conn.prepare("SELECT kind,id FROM hidden_navigation")?;
            stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<HashSet<_>>>()?
        };
        let inbox = projects
            .iter()
            .find(|p| p.is_inbox)
            .cloned()
            .unwrap_or(Project {
                id: INBOX_LOCAL_ID.into(),
                name: "Inbox".into(),
                parent_id: None,
                child_order: 0,
                workspace_id: None,
                is_inbox: true,
                is_shared: false,
                can_assign_tasks: false,
                space_override: None,
                is_hidden: false,
                folder_id: None,
            });
        let mut leading = vec![
            (
                NavRow::Item {
                    id: NavId::Project(inbox.id.clone()),
                    name: "Inbox".into(),
                    count: *project_counts.get(&inbox.id).unwrap_or(&0),
                    is_inbox: true,
                    depth: 0,
                },
                inbox.is_hidden,
            ),
            (
                NavRow::Item {
                    id: NavId::Today,
                    name: "Today".into(),
                    count: today_count,
                    is_inbox: false,
                    depth: 0,
                },
                hidden_navigation.contains(&("view".into(), "today".into())),
            ),
            (
                NavRow::Item {
                    id: NavId::Upcoming,
                    name: "Upcoming".into(),
                    count: upcoming_count,
                    is_inbox: false,
                    depth: 0,
                },
                hidden_navigation.contains(&("view".into(), "upcoming".into())),
            ),
        ];
        leading.extend(filters.into_iter().map(|filter| {
            let is_hidden = hidden_navigation.contains(&("filter".into(), filter.id.clone()));
            (
                NavRow::Item {
                    count: *filter_counts.get(&filter.id).unwrap_or(&0),
                    id: NavId::Filter(filter.id),
                    name: filter.name,
                    is_inbox: false,
                    depth: 0,
                },
                is_hidden,
            )
        }));
        let mut rows = Vec::new();
        let mut hidden_rows = Vec::new();
        for (row, is_hidden) in leading {
            if is_hidden {
                hidden_rows.push(row);
            } else {
                rows.push(row);
            }
        }
        let mut visible_projects = Vec::new();
        let mut hidden_projects = Vec::new();
        for project in &projects {
            if project.is_inbox {
                continue;
            }
            if project.is_hidden {
                hidden_projects.push(project);
            } else {
                visible_projects.push(project);
            }
        }
        let ordered_projects =
            project_hierarchy_rows(&visible_projects, &project_counts, &project_spaces);
        for space in 0..PROJECT_SPACE_COUNT {
            let space_rows = ordered_projects
                .iter()
                .filter(|(root_space, _)| *root_space == space)
                .map(|(_, row)| row.clone())
                .collect::<Vec<_>>();
            if space_rows.is_empty() {
                continue;
            }
            if space > 0 && !rows.is_empty() {
                rows.push(NavRow::Separator);
            }
            rows.extend(space_rows);
        }
        hidden_rows.extend(
            project_hierarchy_rows(&hidden_projects, &project_counts, &project_spaces)
                .into_iter()
                .map(|(_, row)| row),
        );
        if show_hidden && !hidden_rows.is_empty() {
            if !rows.is_empty() {
                rows.push(NavRow::Separator);
            }
            rows.extend(hidden_rows);
        }
        Ok(rows)
    }

    #[cfg(test)]
    pub fn tasks_for(&self, nav: &NavId) -> Result<Vec<Task>> {
        self.tasks_for_view(nav, false)
    }

    pub fn tasks_for_view(&self, nav: &NavId, show_completed: bool) -> Result<Vec<Task>> {
        let conn = self.connect()?;
        if matches!(nav, NavId::Today | NavId::Upcoming) {
            // Both views read every cached task and keep the ones whose due
            // date falls in their window.
            let sql = if show_completed {
                format!(
                    "SELECT {TASK_COLUMNS} FROM tasks WHERE deleted=0 ORDER BY checked,child_order,id"
                )
            } else {
                format!(
                    "SELECT {TASK_COLUMNS} FROM tasks
                     WHERE checked=0 AND deleted=0 ORDER BY child_order,id"
                )
            };
            let mut stmt = conn.prepare(&sql)?;
            let mut tasks = stmt
                .query_map([], row_to_task)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            order_storage::sort_tasks(&conn, &mut tasks)?;
            let today = Local::now().date_naive();
            tasks.retain(|task| {
                let Some(date) = task.due.as_ref().and_then(Due::concrete_date) else {
                    return false;
                };
                match nav {
                    NavId::Today => date <= today,
                    NavId::Upcoming => date >= today && date <= today + chrono::Duration::days(6),
                    NavId::Project(_) | NavId::Filter(_) => unreachable!(),
                }
            });
            tasks.sort_by_cached_key(|task| match nav {
                NavId::Today => (
                    task.checked,
                    task.due.as_ref().and_then(Due::concrete_date),
                    task.child_order,
                ),
                NavId::Upcoming => (
                    false,
                    task.due.as_ref().and_then(Due::concrete_date),
                    task.child_order,
                ),
                NavId::Project(_) | NavId::Filter(_) => unreachable!(),
            });
            return Ok(tasks);
        }
        let (sql, id) = match (nav, show_completed) {
            (NavId::Project(id), true) => (
                format!(
                    "SELECT {TASK_COLUMNS} FROM tasks
                     WHERE project_id=?1 AND deleted=0 ORDER BY checked,child_order,id"
                ),
                id,
            ),
            (NavId::Project(id), false) => (
                format!(
                    "SELECT {TASK_COLUMNS} FROM tasks
                     WHERE project_id=?1 AND checked=0 AND deleted=0 ORDER BY child_order,id"
                ),
                id,
            ),
            (NavId::Filter(id), true) => (
                format!(
                    "SELECT {TASK_COLUMNS_T} FROM filter_tasks ft JOIN tasks t ON t.id=ft.task_id
                     WHERE ft.filter_id=?1 AND t.deleted=0 ORDER BY t.checked,t.child_order,t.id"
                ),
                id,
            ),
            (NavId::Filter(id), false) => (
                format!(
                    "SELECT {TASK_COLUMNS_T} FROM filter_tasks ft JOIN tasks t ON t.id=ft.task_id
                     WHERE ft.filter_id=?1 AND t.checked=0 AND t.deleted=0
                     ORDER BY t.child_order,t.id"
                ),
                id,
            ),
            (NavId::Today | NavId::Upcoming, _) => unreachable!(),
        };
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([id], row_to_task)?;
        let mut tasks = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        order_storage::sort_tasks(&conn, &mut tasks)?;
        Ok(tasks)
    }

    pub fn tasks_for_search(&self) -> Result<Vec<(Task, String)>> {
        let conn = self.connect()?;
        // The project name follows the task columns, so `row_to_task` keeps
        // reading the same positions.
        let sql = format!(
            "SELECT {TASK_COLUMNS_T},COALESCE(p.name,'{UNKNOWN_PROJECT}')
             FROM tasks t LEFT JOIN projects p ON p.id=t.project_id AND p.deleted=0
             WHERE t.deleted=0 AND t.checked=0
             ORDER BY lower(t.content),t.child_order,t.id"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| Ok((row_to_task(row)?, row.get(13)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn project(&self, id: &str) -> Result<Option<Project>> {
        let conn = self.connect()?;
        let resolved = resolve_project_id_from(&conn, id)?.unwrap_or_else(|| id.to_owned());
        project_from(&conn, &resolved)
    }

    pub fn project_named(&self, name: &str) -> Result<Option<Project>> {
        let mut matches = self
            .projects()?
            .into_iter()
            .filter(|project| project.name.eq_ignore_ascii_case(name));
        let first = matches.next();
        if first.is_some() && matches.next().is_some() {
            bail!("multiple projects are named '#{name}'");
        }
        Ok(first)
    }

    pub fn add_project(&self, name: &str) -> Result<String> {
        let id = format!("local:{}", Uuid::new_v4());
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let child_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(child_order),-1)+1 FROM projects
             WHERE deleted=0 AND parent_id IS NULL",
            [],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO projects(id,name,parent_id,child_order,workspace_id,is_inbox,is_shared,
                                   can_assign,space_override,is_hidden,deleted)
             VALUES(?1,?2,NULL,?3,NULL,0,0,0,NULL,0,0)",
            params![id, name, child_order],
        )?;
        queue(
            &tx,
            &id,
            Operation::AddProject {
                name: name.to_owned(),
            },
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn rename_project(&self, id: &str, name: &str) -> Result<String> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let id = resolve_project_id_from(&tx, id)?.unwrap_or_else(|| id.to_owned());
        let project = project_from(&tx, &id)?.context("project is no longer available")?;
        anyhow::ensure!(!project.is_inbox, "Inbox cannot be renamed");
        tx.execute("UPDATE projects SET name=?2 WHERE id=?1", params![id, name])?;
        queue_project_rename(&tx, &id, name)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn task(&self, id: &str) -> Result<Option<Task>> {
        let conn = self.connect()?;
        let resolved = resolve_task_id_from(&conn, id)?.unwrap_or_else(|| id.to_owned());
        task_from(&conn, &resolved)
    }

    pub fn add_filter(&self, name: &str, query: &str, is_favorite: bool) -> Result<String> {
        let id = format!("local:{}", Uuid::new_v4());
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let item_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(item_order),-1)+1 FROM filters WHERE deleted=0",
            [],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO filters(id,name,query,item_order,is_favorite,workspace_id,is_frozen,deleted)
             VALUES(?1,?2,?3,?4,?5,NULL,0,0)",
            params![id, name, query, item_order, is_favorite],
        )?;
        queue(
            &tx,
            &id,
            Operation::AddFilter {
                name: name.to_owned(),
                query: query.to_owned(),
                is_favorite,
            },
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn update_filter(
        &self,
        id: &str,
        name: &str,
        query: &str,
        is_favorite: bool,
    ) -> Result<()> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let id = resolve_filter_id_from(&tx, id)?.unwrap_or_else(|| id.to_owned());
        let filter = filter_from(&tx, &id)?.context("filter is no longer available")?;
        anyhow::ensure!(!filter.is_frozen, "this filter is read-only");
        tx.execute(
            "UPDATE filters SET name=?2,query=?3,is_favorite=?4 WHERE id=?1",
            params![id, name, query, is_favorite],
        )?;
        if !is_favorite {
            tx.execute("DELETE FROM filter_tasks WHERE filter_id=?1", [&id])?;
        }
        queue_filter_change(
            &tx,
            &id,
            name,
            query,
            is_favorite,
            filter.workspace_id.is_some(),
        )?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub fn add_task(&self, expression: &str, project: &Project) -> Result<String> {
        self.add_task_with_description(expression, "", project)
    }

    pub fn add_task_with_description(
        &self,
        expression: &str,
        description: &str,
        project: &Project,
    ) -> Result<String> {
        self.add_task_with_parent(
            expression,
            description,
            project,
            None,
            TaskAddPosition::Natural,
        )
    }

    #[cfg(test)]
    pub fn add_task_at_top(&self, expression: &str, project: &Project) -> Result<String> {
        self.add_task_at_top_with_description(expression, "", project)
    }

    pub fn add_task_at_top_with_description(
        &self,
        expression: &str,
        description: &str,
        project: &Project,
    ) -> Result<String> {
        self.add_task_with_parent(expression, description, project, None, TaskAddPosition::Top)
    }

    #[cfg(test)]
    pub fn add_task_at_bottom(&self, expression: &str, project: &Project) -> Result<String> {
        self.add_task_at_bottom_with_description(expression, "", project)
    }

    pub fn add_task_at_bottom_with_description(
        &self,
        expression: &str,
        description: &str,
        project: &Project,
    ) -> Result<String> {
        self.add_task_with_parent(
            expression,
            description,
            project,
            None,
            TaskAddPosition::Bottom,
        )
    }

    #[cfg(test)]
    pub fn add_child_task(
        &self,
        expression: &str,
        project: &Project,
        parent_id: &str,
    ) -> Result<String> {
        self.add_child_task_with_description(expression, "", project, parent_id)
    }

    pub fn add_child_task_with_description(
        &self,
        expression: &str,
        description: &str,
        project: &Project,
        parent_id: &str,
    ) -> Result<String> {
        self.add_task_with_parent(
            expression,
            description,
            project,
            Some(parent_id),
            TaskAddPosition::Natural,
        )
    }

    fn add_task_with_parent(
        &self,
        expression: &str,
        description: &str,
        project: &Project,
        parent_id: Option<&str>,
        position: TaskAddPosition,
    ) -> Result<String> {
        let id = format!("local:{}", Uuid::new_v4());
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let project_id =
            resolve_project_id_from(&tx, &project.id)?.unwrap_or_else(|| project.id.clone());
        let project = project_from(&tx, &project_id)?.context("task project no longer exists")?;
        if let Some(parent_id) = parent_id {
            let parent = task_from(&tx, parent_id)?.context("parent task no longer exists")?;
            anyhow::ensure!(!parent.checked, "cannot add a subtask to a completed task");
            anyhow::ensure!(
                parent.project_id == project.id,
                "parent and child tasks must be in the same project"
            );
        }
        let section_id = parent_id
            .map(|id| task_from(&tx, id).map(|task| task.and_then(|task| task.section_id)))
            .transpose()?
            .flatten();
        let next_order: i64 = if position == TaskAddPosition::Top {
            tx.execute(
                "UPDATE tasks SET child_order=child_order+1
                 WHERE project_id=?1 AND parent_id IS ?2 AND section_id IS ?3 AND checked=0 AND deleted=0",
                params![project.id, parent_id, section_id],
            )?;
            0
        } else {
            tx.query_row(
                "SELECT COALESCE(MAX(child_order),-1)+1 FROM tasks
                  WHERE project_id=?1 AND parent_id IS ?2 AND section_id IS ?3 AND checked=0 AND deleted=0",
                params![project.id, parent_id, section_id],
                |r| r.get(0),
            )?
        };
        let target_order = match position {
            TaskAddPosition::Natural => None,
            TaskAddPosition::Top | TaskAddPosition::Bottom => Some(next_order),
        };
        tx.execute(
            "INSERT INTO tasks(id,project_id,parent_id,content,description,child_order,section_id)
              VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                id,
                project.id,
                parent_id,
                expression.trim(),
                description,
                next_order,
                section_id
            ],
        )?;
        queue(
            &tx,
            &id,
            Operation::QuickAdd {
                expression: expression.trim().to_owned(),
                description: description.to_owned(),
                project_id: project.id.clone(),
                project_name: project.name.clone(),
                parent_id: parent_id.map(str::to_owned),
                target_order,
                placement: Some(if position == TaskAddPosition::Top {
                    Placement::Top
                } else {
                    Placement::Bottom
                }),
            },
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn set_task_parent(&self, id: &str, parent_id: Option<&str>) -> Result<()> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let id = resolve_task_id_from(&tx, id)?.unwrap_or_else(|| id.to_owned());
        let parent_id = parent_id
            .map(|parent_id| {
                resolve_task_id_from(&tx, parent_id)
                    .map(|resolved| resolved.unwrap_or_else(|| parent_id.to_owned()))
            })
            .transpose()?;
        let task = task_from(&tx, &id)?.context("selected task no longer exists")?;
        anyhow::ensure!(
            !task.checked,
            "cannot change the hierarchy of a completed task"
        );
        if let Some(parent_id) = parent_id.as_deref() {
            let mut ancestor_id = Some(parent_id.to_owned());
            let mut visited = HashSet::new();
            while let Some(id) = ancestor_id {
                anyhow::ensure!(id != task.id, "a task cannot become its own descendant");
                anyhow::ensure!(
                    visited.insert(id.clone()),
                    "task hierarchy contains a cycle"
                );
                let ancestor = task_from(&tx, &id)?.context("new parent task no longer exists")?;
                anyhow::ensure!(
                    ancestor.project_id == task.project_id,
                    "parent and child tasks must be in the same project"
                );
                anyhow::ensure!(!ancestor.checked, "a completed task cannot become a parent");
                ancestor_id = ancestor.parent_id;
            }
        }
        let section_id = if let Some(parent) = parent_id.as_deref() {
            task_from(&tx, parent)?.and_then(|task| task.section_id)
        } else {
            task.section_id.clone()
        };
        let next_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(child_order),-1)+1 FROM tasks
              WHERE project_id=?1 AND parent_id IS ?2 AND id<>?3 AND section_id IS ?4",
            params![task.project_id, parent_id, id, section_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "UPDATE tasks SET parent_id=?2,child_order=?3,section_id=?4 WHERE id=?1",
            params![id, parent_id, next_order, section_id],
        )?;
        tx.execute(
            "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT t.id FROM tasks t JOIN tree ON t.parent_id=tree.id) UPDATE tasks SET section_id=?2 WHERE id IN (SELECT id FROM tree)",
            params![id, section_id],
        )?;
        order_storage::local_position(&tx, None, &order_storage::task_scope(&task), 0)?;
        order_storage::local_position(
            &tx,
            Some(&id),
            &OrderScope::Tasks {
                project_id: task.project_id.clone(),
                parent_id: parent_id.clone(),
                section_id: section_id.clone(),
            },
            i64::MAX,
        )?;
        let next_order =
            tx.query_row("SELECT child_order FROM tasks WHERE id=?1", [&id], |row| {
                row.get(0)
            })?;
        queue(
            &tx,
            &id,
            Operation::MoveTaskParent {
                parent_id: parent_id.clone(),
                project_id: task.project_id.clone(),
                section_id: section_id.clone(),
            },
        )?;
        order_storage::queue_plan(
            &tx,
            &id,
            OrderScope::Tasks {
                project_id: task.project_id,
                parent_id,
                section_id,
            },
            vec![TaskOrder {
                id: id.clone(),
                child_order: next_order,
            }],
            false,
        )?;
        tx.execute(
            "UPDATE outbox SET error=NULL WHERE entity_id=?1 AND json_extract(payload,'$.kind')='quick_add' AND json_extract(checkpoint,'$.parsed.id') IS NOT NULL",
            [&id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn edit_task(&self, id: &str, content: &str, description: &str) -> Result<()> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let id = resolve_task_id_from(&tx, id)?.unwrap_or_else(|| id.to_owned());
        let changed = tx.execute(
            "UPDATE tasks SET content=?2,description=?3 WHERE id=?1",
            params![id, content, description],
        )?;
        anyhow::ensure!(changed == 1, "selected task no longer exists");
        supersede_rejected_task_updates(&tx, &id, false)?;
        let failed_add: Option<(i64, String, String)> = tx
            .query_row(
                "SELECT seq,payload,checkpoint FROM outbox WHERE entity_id=?1 AND error IS NOT NULL ORDER BY seq LIMIT 1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((seq, payload, checkpoint)) = failed_add
            && let Operation::QuickAdd {
                project_id,
                project_name,
                parent_id,
                target_order,
                placement,
                ..
            } = serde_json::from_str(&payload)?
        {
            let checkpoint: serde_json::Value = serde_json::from_str(&checkpoint)?;
            if checkpoint.get("parsed").is_none() {
                let operation = Operation::QuickAdd {
                    expression: content.into(),
                    description: description.into(),
                    project_id,
                    project_name,
                    parent_id,
                    target_order,
                    placement,
                };
                tx.execute(
                    "UPDATE outbox SET payload=?2,uuid=?3,claimed=0,error=NULL,checkpoint='null' WHERE seq=?1",
                    params![seq, serde_json::to_string(&operation)?, Uuid::new_v4().to_string()],
                )?;
                tx.commit()?;
                return Ok(());
            }
            tx.execute("UPDATE outbox SET error=NULL WHERE seq=?1", [seq])?;
        }
        queue(
            &tx,
            &id,
            Operation::QuickEdit {
                expression: content.into(),
                description: description.into(),
                update_uuid: Uuid::new_v4().to_string(),
                move_uuid: Uuid::new_v4().to_string(),
                delete_uuid: Uuid::new_v4().to_string(),
            },
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Rename only titles, atomically, without invoking Quick Add parsing or
    /// writing descriptions and other metadata back to the server.
    pub fn rename_tasks(&self, titles: &[TaskTitle]) -> Result<(Vec<TaskTitle>, Vec<TaskTitle>)> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let mut seen = HashSet::new();
        let mut before = Vec::new();
        let mut after = Vec::new();
        for title in titles {
            anyhow::ensure!(
                !title.content.trim().is_empty(),
                "Task titles cannot be empty"
            );
            anyhow::ensure!(
                !title.content.contains(['\n', '\r']),
                "Each task title must occupy one line"
            );
            let id = resolve_task_id_from(&tx, &title.id)?.unwrap_or_else(|| title.id.clone());
            anyhow::ensure!(
                seen.insert(id.clone()),
                "A task appears more than once in the rename batch"
            );
            let current =
                task_from(&tx, &id)?.context("A task to rename is no longer available")?;
            if current.content == title.content {
                continue;
            }
            before.push(TaskTitle {
                id: id.clone(),
                content: current.content,
            });
            after.push(TaskTitle {
                id: id.clone(),
                content: title.content.clone(),
            });
            tx.execute(
                "UPDATE tasks SET content=?2 WHERE id=?1",
                params![id, title.content],
            )?;
            tx.execute("DELETE FROM outbox WHERE entity_id=?1 AND error IS NOT NULL AND json_extract(payload,'$.kind')='rename_task'", [&id])?;
            queue(
                &tx,
                &id,
                Operation::RenameTask {
                    content: title.content.clone(),
                },
            )?;
        }
        tx.commit()?;
        Ok((before, after))
    }

    pub fn resolve_task_ids<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<Vec<String>> {
        let conn = self.connect()?;
        ids.into_iter()
            .map(|id| Ok(resolve_task_id_from(&conn, id)?.unwrap_or_else(|| id.to_owned())))
            .collect()
    }

    pub fn update_due(&self, id: &str, due_string: &str) -> Result<()> {
        let due = if due_string.trim().is_empty() {
            None
        } else {
            Some(Due {
                string: Some(due_string.trim().into()),
                ..Due::default()
            })
        };
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let id = resolve_task_id_from(&tx, id)?.unwrap_or_else(|| id.to_owned());
        let changed = tx.execute(
            "UPDATE tasks SET due_json=?2 WHERE id=?1",
            params![id, due.map(|d| serde_json::to_string(&d)).transpose()?],
        )?;
        anyhow::ensure!(changed == 1, "selected task no longer exists");
        remove_pending_due_updates(&tx, &id)?;
        queue(
            &tx,
            &id,
            Operation::UpdateDue {
                due_string: due_string.trim().into(),
            },
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn update_labels(&self, id: &str, labels: &[String]) -> Result<()> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let id = resolve_task_id_from(&tx, id)?.unwrap_or_else(|| id.to_owned());
        let changed = tx.execute(
            "UPDATE tasks SET labels_json=?2 WHERE id=?1",
            params![id, serde_json::to_string(labels)?],
        )?;
        anyhow::ensure!(changed == 1, "selected task no longer exists");
        queue(
            &tx,
            &id,
            Operation::UpdateLabels {
                labels: labels.to_vec(),
            },
        )?;
        tx.commit()?;
        Ok(())
    }

    /// `priority` uses Todoist's own numbering, where 4 is p1 and 1 is p4.
    /// Returns false when the task already has that priority and nothing
    /// pending could still change it.
    pub fn update_priority(&self, id: &str, priority: u8) -> Result<bool> {
        anyhow::ensure!(
            (1..=4).contains(&priority),
            "priority must be between 1 and 4"
        );
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let id = resolve_task_id_from(&tx, id)?.unwrap_or_else(|| id.to_owned());
        let task = task_from(&tx, &id)?.context("selected task no longer exists")?;
        let rejected = has_rejected_operation(&tx, &id, &["update_priority"])?;
        // A queued expression Todoist has not parsed yet can still change the
        // priority remotely, so an explicit choice must be recorded even when
        // the cached value already matches it.
        if task.priority == priority && !rejected && !has_pending_priority_expression(&tx, &id)? {
            return Ok(false);
        }
        tx.execute(
            "UPDATE tasks SET priority=?2 WHERE id=?1",
            params![id, priority],
        )?;
        remove_pending_priority_updates(&tx, &id)?;
        queue(&tx, &id, Operation::UpdatePriority { priority })?;
        tx.commit()?;
        Ok(true)
    }

    pub fn project_collaborators(&self, project_id: &str) -> Result<Vec<RemoteCollaborator>> {
        let conn = self.connect()?;
        let id = resolve_project_id_from(&conn, project_id)?.unwrap_or_else(|| project_id.into());
        collaborators_for_project(&conn, &id)
    }

    pub fn collaborator_name(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT full_name FROM collaborators WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn update_assignee(&self, id: &str, responsible_uid: Option<&str>) -> Result<bool> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let id = resolve_task_id_from(&tx, id)?.unwrap_or_else(|| id.into());
        let task = task_from(&tx, &id)?.context("selected task no longer exists")?;
        let project =
            project_from(&tx, &task.project_id)?.context("task project no longer exists")?;
        anyhow::ensure!(
            project.can_assign_tasks || project.is_shared || project.workspace_id.is_some(),
            "Assignees are available only in team or shared projects"
        );
        let assignee = if let Some(uid) = responsible_uid {
            Some(
                collaborators_for_project(&tx, &task.project_id)?
                    .into_iter()
                    .find(|person| person.id == uid)
                    .context("Collaborator is no longer available in this project; synchronize and retry")?,
            )
        } else {
            None
        };
        let rejected = has_rejected_operation(&tx, &id, &["update_assignee"])?;
        if task.responsible_uid.as_deref() == responsible_uid
            && !rejected
            && !has_pending_assignee_edit(&tx, &id)?
        {
            return Ok(false);
        }
        tx.execute(
            "UPDATE tasks SET responsible_uid=?2,assignee_name=?3 WHERE id=?1",
            params![
                id,
                responsible_uid,
                assignee.as_ref().map(|person| &person.full_name)
            ],
        )?;
        supersede_rejected_assignments(&tx, &id)?;
        queue(
            &tx,
            &id,
            Operation::UpdateAssignee {
                responsible_uid: responsible_uid.map(str::to_owned),
            },
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn set_task_completed(&self, id: &str, completed: bool) -> Result<()> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let id = resolve_task_id_from(&tx, id)?.unwrap_or_else(|| id.to_owned());
        let task = task_from(&tx, &id)?.context("selected task no longer exists")?;
        if completed && let Some(recurring) = task.due.as_ref().filter(|due| due.is_recurring) {
            let due = recurring.next_occurrence();
            tx.execute(
                "UPDATE tasks SET checked=0,due_json=?2 WHERE id=?1",
                params![id, serde_json::to_string(&due)?],
            )?;
        } else if completed {
            let closing = tx
                .prepare(
                    "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT t.id FROM tasks t JOIN tree ON t.parent_id=tree.id)
                SELECT t.id,t.project_id,t.parent_id,t.section_id FROM tasks t JOIN tree ON t.id=tree.id WHERE t.checked=0 AND t.deleted=0 ORDER BY t.child_order,t.id",
                )?
                .query_map([&id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        OrderScope::Tasks {
                            project_id: row.get(1)?,
                            parent_id: row.get(2)?,
                            section_id: row.get(3)?,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut next = HashMap::new();
            for (id, scope) in closing {
                let rank = if let Some(rank) = next.get(&scope) {
                    *rank
                } else {
                    let OrderScope::Tasks {
                        project_id,
                        parent_id,
                        section_id,
                    } = &scope
                    else {
                        unreachable!()
                    };
                    tx.query_row(
                        "SELECT COALESCE(MAX(child_order),-1)+1 FROM tasks WHERE project_id=?1 AND parent_id IS ?2 AND section_id IS ?3 AND checked=1 AND deleted=0",
                        params![project_id, parent_id, section_id],
                        |row| row.get::<_, i64>(0),
                    )?
                };
                tx.execute(
                    "UPDATE tasks SET child_order=?2 WHERE id=?1",
                    params![id, rank],
                )?;
                next.insert(scope, rank + 1);
            }
            tx.execute(
                "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT t.id FROM tasks t JOIN tree ON t.parent_id=tree.id)
                UPDATE tasks SET checked=1 WHERE id IN (SELECT id FROM tree)",
                [&id],
            )?;
            order_storage::local_position(&tx, None, &order_storage::task_scope(&task), 0)?;
        } else {
            let mut next = Some(id.clone());
            let mut visited = HashSet::new();
            let mut scopes = Vec::new();
            while let Some(current) = next {
                if !visited.insert(current.clone()) {
                    break;
                }
                let Some(ancestor) = task_from(&tx, &current)? else {
                    break;
                };
                if ancestor.checked {
                    let rank: i64 = tx.query_row(
                        "SELECT COALESCE(MAX(child_order),-1)+1 FROM tasks WHERE project_id=?1 AND parent_id IS ?2 AND section_id IS ?3 AND checked=0 AND deleted=0",
                        params![ancestor.project_id, ancestor.parent_id, ancestor.section_id],
                        |row| row.get(0),
                    )?;
                    tx.execute(
                        "UPDATE tasks SET child_order=?2 WHERE id=?1",
                        params![ancestor.id, rank],
                    )?;
                }
                scopes.push(order_storage::task_scope(&ancestor));
                next = ancestor.parent_id;
            }
            tx.execute(
                "WITH RECURSIVE ancestors(id) AS (SELECT ?1 UNION SELECT t.parent_id FROM tasks t JOIN ancestors a ON t.id=a.id WHERE t.parent_id IS NOT NULL)
                UPDATE tasks SET checked=0 WHERE id IN (SELECT id FROM ancestors)",
                [&id],
            )?;
            for scope in scopes {
                order_storage::local_position(&tx, None, &scope, 0)?;
            }
        }
        queue(
            &tx,
            &id,
            if completed {
                Operation::CompleteTask
            } else {
                Operation::UncompleteTask
            },
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn apply_synced_task_edit(&self, task: &Task, completed_seq: i64) -> Result<()> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let mut task = task.clone();
        let current =
            task_from_including_deleted(&tx, &task.id)?.context("edited task no longer exists")?;
        preserve_pending_task_fields(&tx, &task.id.clone(), completed_seq, &current, &mut task)?;
        if current.project_id != task.project_id || current.section_id != task.section_id {
            tx.execute(
                "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT t.id FROM tasks t JOIN tree ON t.parent_id=tree.id)
                UPDATE tasks SET project_id=?2,section_id=?3 WHERE id IN (SELECT id FROM tree)",
                params![task.id, task.project_id, task.section_id],
            )?;
        }
        {
            tx.execute(
                "UPDATE tasks SET project_id=?2,content=?3,description=?4,labels_json=?5,
                  due_json=?6,priority=?7,parent_id=?8,section_id=?9,responsible_uid=?10,assignee_name=?11 WHERE id=?1",
                params![
                    task.id,
                    task.project_id,
                    task.content,
                    task.description,
                    serde_json::to_string(&task.labels)?,
                    task.due.as_ref().map(serde_json::to_string).transpose()?,
                    task.priority,
                    task.parent_id,
                    task.section_id,
                    task.responsible_uid,
                    task.assignee,
                ],
            )?;
        }
        if current.project_id != task.project_id || current.section_id != task.section_id {
            order_storage::local_position(&tx, None, &order_storage::task_scope(&current), 0)?;
            order_storage::local_position(
                &tx,
                Some(&task.id),
                &order_storage::task_scope(&task),
                i64::MAX,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn task_move_restriction(
        &self,
        id: &str,
        project_id: &str,
    ) -> Result<Option<&'static str>> {
        let conn = self.connect()?;
        let id = resolve_task_id_from(&conn, id)?.unwrap_or_else(|| id.into());
        let task = task_from(&conn, &id)?.context("selected task no longer exists")?;
        let rejected = has_rejected_operation(&conn, &id, &TASK_MOVE_KINDS)?;
        // After a rejected optimistic move the cached task can be displayed at
        // its intended destination; ordering metadata retains its server scope.
        let source = if rejected {
            conn.query_row(
                "SELECT scope FROM order_meta WHERE resource='task' AND id=?1",
                [&id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|scope| serde_json::from_str::<OrderScope>(&scope).ok())
            .and_then(|scope| match scope {
                OrderScope::Tasks { project_id, .. } => Some(project_id),
                _ => None,
            })
            .unwrap_or(task.project_id)
        } else {
            task.project_id
        };
        let source = project_from(&conn, &source)?;
        let project_id =
            resolve_project_id_from(&conn, project_id)?.unwrap_or_else(|| project_id.into());
        let destination =
            project_from(&conn, &project_id)?.context("destination project no longer exists")?;
        Ok(source
            .and_then(|source| source.workspace_id)
            .filter(|workspace| destination.workspace_id.as_ref() != Some(workspace))
            .map(|_| "Todoist does not support moving individual tasks out of a team workspace. Choose another project in the same team."))
    }

    pub fn move_task(&self, id: &str, project_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let id = resolve_task_id_from(&tx, id)?.unwrap_or_else(|| id.to_owned());
        let original = task_from(&tx, &id)?.context("selected task no longer exists")?;
        supersede_rejected_task_moves(&tx, &id)?;
        let project_id =
            resolve_project_id_from(&tx, project_id)?.unwrap_or_else(|| project_id.to_owned());
        let next_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(child_order),-1)+1 FROM tasks WHERE project_id=?1",
            [&project_id],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            project_from(&tx, &project_id)?.is_some(),
            "destination project no longer exists"
        );
        tx.execute(
            "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT t.id FROM tasks t JOIN tree ON t.parent_id=tree.id)
            UPDATE tasks SET project_id=?2,section_id=NULL WHERE id IN (SELECT id FROM tree)",
            params![id, project_id],
        )?;
        let changed = tx.execute(
            "UPDATE tasks SET project_id=?2,parent_id=NULL,child_order=?3 WHERE id=?1",
            params![id, project_id, next_order],
        )?;
        anyhow::ensure!(changed == 1, "selected task no longer exists");
        order_storage::local_position(&tx, None, &order_storage::task_scope(&original), 0)?;
        order_storage::local_position(
            &tx,
            Some(&id),
            &OrderScope::Tasks {
                project_id: project_id.clone(),
                parent_id: None,
                section_id: None,
            },
            i64::MAX,
        )?;
        let next_order =
            tx.query_row("SELECT child_order FROM tasks WHERE id=?1", [&id], |row| {
                row.get(0)
            })?;
        queue(
            &tx,
            &id,
            Operation::MoveTask {
                project_id: project_id.clone(),
            },
        )?;
        order_storage::queue_plan(
            &tx,
            &id,
            OrderScope::Tasks {
                project_id,
                parent_id: None,
                section_id: None,
            },
            vec![TaskOrder {
                id: id.clone(),
                child_order: next_order,
            }],
            false,
        )?;
        tx.execute(
            "UPDATE outbox SET error=NULL WHERE entity_id=?1 AND json_extract(payload,'$.kind')='quick_add' AND json_extract(checkpoint,'$.parsed.id') IS NOT NULL",
            [&id],
        )?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub fn apply_task_snapshot(&self, target: &Task) -> Result<String> {
        self.apply_task_snapshots(std::slice::from_ref(target), None)
            .map(|ids| ids[0].clone())
    }

    pub fn apply_task_snapshots(
        &self,
        targets: &[Task],
        recurring_undo: Option<bool>,
    ) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let mut ids = Vec::new();
        for (index, target) in targets.iter().enumerate() {
            let recurring_root = index == 0
                && !target.checked
                && target.due.as_ref().is_some_and(|due| due.is_recurring);
            let id = Self::apply_task_snapshot_in(
                &tx,
                target,
                recurring_root && recurring_undo == Some(false),
            )?;
            if recurring_root
                && let Some(undo) = recurring_undo
                && let Some(due) = target.due.as_ref()
            {
                queue(
                    &tx,
                    &id,
                    if undo {
                        Operation::RestoreRecurring { due: due.clone() }
                    } else {
                        Operation::CompleteTask
                    },
                )?;
            }
            ids.push(id);
        }
        tx.commit()?;
        Ok(ids)
    }

    fn apply_task_snapshot_in(
        tx: &Transaction<'_>,
        target: &Task,
        suppress_due: bool,
    ) -> Result<String> {
        let id = resolve_task_id_from(tx, &target.id)?.unwrap_or_else(|| target.id.clone());
        supersede_rejected_task_updates(tx, &id, false)?;
        let current = task_from(tx, &id)?.context("task to restore no longer exists")?;
        let target_project_id = resolve_project_id_from(tx, &target.project_id)?
            .unwrap_or_else(|| target.project_id.clone());
        let target_parent_id = target
            .parent_id
            .as_deref()
            .map(|parent_id| {
                resolve_task_id_from(tx, parent_id)
                    .map(|resolved| resolved.unwrap_or_else(|| parent_id.to_owned()))
            })
            .transpose()?;
        if current.project_id != target_project_id
            || current.parent_id != target_parent_id
            || current.section_id != target.section_id
        {
            supersede_rejected_task_moves(tx, &id)?;
        }
        if current.project_id != target_project_id {
            tx.execute(
                "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT t.id FROM tasks t JOIN tree ON t.parent_id=tree.id)
                UPDATE tasks SET project_id=?2,section_id=?3 WHERE id IN (SELECT id FROM tree)",
                params![id, target_project_id, target.section_id],
            )?;
        }
        tx.execute(
            "UPDATE tasks SET project_id=?2,content=?3,description=?4,labels_json=?5,
             due_json=?6,priority=?7,child_order=?8,checked=?9,parent_id=?10,section_id=?11,responsible_uid=?12,assignee_name=?13,deleted=0 WHERE id=?1",
            params![
                id,
                target_project_id,
                target.content,
                target.description,
                serde_json::to_string(&target.labels)?,
                target.due.as_ref().map(serde_json::to_string).transpose()?,
                target.priority,
                target.child_order,
                target.checked,
                target_parent_id,
                target.section_id,
                target.responsible_uid,
                target.assignee
            ],
        )?;
        if !target.checked {
            order_storage::local_position(
                tx,
                Some(&id),
                &OrderScope::Tasks {
                    project_id: target_project_id.clone(),
                    parent_id: target_parent_id.clone(),
                    section_id: target.section_id.clone(),
                },
                target.child_order,
            )?;
        }
        if current.project_id != target_project_id
            || current.parent_id != target_parent_id
            || current.section_id != target.section_id
            || target.checked
        {
            order_storage::local_position(tx, None, &order_storage::task_scope(&current), 0)?;
        }
        if current.checked && !target.checked {
            queue(tx, &id, Operation::RestoreCompletion { completed: false })?;
        }
        if current.content != target.content || current.description != target.description {
            queue(
                tx,
                &id,
                Operation::UpdateTask {
                    content: target.content.clone(),
                    description: target.description.clone(),
                },
            )?;
        }
        if current.due != target.due && !suppress_due {
            remove_pending_due_updates(tx, &id)?;
            queue(
                tx,
                &id,
                Operation::RestoreDue {
                    due: target.due.clone(),
                },
            )?;
        }
        if current.labels != target.labels {
            queue(
                tx,
                &id,
                Operation::UpdateLabels {
                    labels: target.labels.clone(),
                },
            )?;
        }
        if current.priority != target.priority {
            queue(
                tx,
                &id,
                Operation::UpdatePriority {
                    priority: target.priority,
                },
            )?;
        }
        if current.project_id != target_project_id {
            queue(
                tx,
                &id,
                Operation::MoveTask {
                    project_id: target_project_id.clone(),
                },
            )?;
        }
        if current.parent_id != target_parent_id
            || (current.project_id != target_project_id && target_parent_id.is_some())
            || current.section_id != target.section_id
            || (current.project_id != target_project_id && target.section_id.is_some())
        {
            queue(
                tx,
                &id,
                Operation::MoveTaskParent {
                    parent_id: target_parent_id.clone(),
                    project_id: target_project_id.clone(),
                    section_id: target.section_id.clone(),
                },
            )?;
        }
        // A pending Quick Edit may still resolve +name remotely after this undo.
        // Queue a compensating assignment even when the IDs currently agree,
        // and assign only once the task is back in its snapshot's project.
        if current.responsible_uid != target.responsible_uid
            || (current.project_id != target_project_id && target.responsible_uid.is_some())
            || has_pending_assignee_edit(tx, &id)?
        {
            supersede_rejected_assignments(tx, &id)?;
            queue(
                tx,
                &id,
                Operation::UpdateAssignee {
                    responsible_uid: target.responsible_uid.clone(),
                },
            )?;
        }
        if !current.checked && target.checked {
            queue(
                tx,
                &id,
                Operation::RestoreCompletion {
                    completed: target.checked,
                },
            )?;
        }
        if current.child_order != target.child_order
            || current.parent_id != target_parent_id
            || current.project_id != target_project_id
            || current.section_id != target.section_id
            || (current.checked && !target.checked)
        {
            order_storage::queue_plan(
                tx,
                &id,
                OrderScope::Tasks {
                    project_id: target_project_id,
                    parent_id: target_parent_id,
                    section_id: target.section_id.clone(),
                },
                vec![TaskOrder {
                    id: id.clone(),
                    child_order: target.child_order,
                }],
                false,
            )?;
        }
        Ok(id)
    }

    pub fn delete_task(&self, id: &str) -> Result<String> {
        let conn = self.connect()?;
        let id = resolve_task_id_from(&conn, id)?.unwrap_or_else(|| id.to_owned());
        let tx = conn.unchecked_transaction()?;
        let original = task_from(&tx, &id)?.context("task to undo no longer exists")?;
        supersede_rejected_task_updates(&tx, &id, true)?;
        tx.execute("UPDATE outbox SET error=NULL WHERE entity_id=?1", [&id])?;
        let changed = tx.execute("UPDATE tasks SET deleted=1 WHERE id=?1", [&id])?;
        anyhow::ensure!(changed == 1, "task to undo no longer exists");
        order_storage::local_position(&tx, None, &order_storage::task_scope(&original), 0)?;
        queue(&tx, &id, Operation::DeleteTask)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn delete_task_tree(&self, id: &str) -> Result<Vec<Task>> {
        let conn = self.connect()?;
        let id = resolve_task_id_from(&conn, id)?.unwrap_or_else(|| id.to_owned());
        let root = task_from(&conn, &id)?.context("selected task no longer exists")?;
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM tasks
             WHERE project_id=?1 AND deleted=0 ORDER BY child_order,id"
        );
        let mut stmt = conn.prepare(&sql)?;
        let project_tasks = stmt
            .query_map([root.project_id.as_str()], row_to_task)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        let mut remaining = project_tasks
            .into_iter()
            .map(|task| (task.id.clone(), task))
            .collect::<HashMap<_, _>>();
        let mut tree = Vec::new();
        append_deleted_task_tree(&id, &mut remaining, &mut tree);
        anyhow::ensure!(!tree.is_empty(), "selected task no longer exists");

        let tx = conn.unchecked_transaction()?;
        for task in &tree {
            supersede_rejected_task_updates(&tx, &task.id, true)?;
            tx.execute(
                "UPDATE outbox SET error=NULL WHERE entity_id=?1",
                [&task.id],
            )?;
            tx.execute("UPDATE tasks SET deleted=1 WHERE id=?1", [&task.id])?;
        }
        order_storage::local_position(&tx, None, &order_storage::task_scope(&root), 0)?;
        queue(&tx, &id, Operation::DeleteTask)?;
        tx.commit()?;
        Ok(tree)
    }

    pub fn restore_deleted_tasks(&self, snapshots: &[Task]) -> Result<Vec<Task>> {
        let root = snapshots
            .first()
            .context("deleted task snapshot is empty")?;
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let root_id = resolve_task_id_from(&tx, &root.id)?.unwrap_or_else(|| root.id.clone());
        let pending_delete = {
            let mut stmt =
                tx.prepare("SELECT seq,payload FROM outbox WHERE entity_id=?1 AND claimed=0")?;
            stmt.query_map([root_id.as_str()], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .filter_map(|row| match row {
                Ok((seq, payload))
                    if matches!(
                        serde_json::from_str::<Operation>(&payload),
                        Ok(Operation::DeleteTask)
                    ) =>
                {
                    Some(Ok(seq))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if !pending_delete.is_empty() {
            for seq in pending_delete {
                tx.execute("DELETE FROM outbox WHERE seq=?1", [seq])?;
            }
            let mut restored = Vec::with_capacity(snapshots.len());
            for snapshot in snapshots {
                let id =
                    resolve_task_id_from(&tx, &snapshot.id)?.unwrap_or_else(|| snapshot.id.clone());
                let changed = tx.execute("UPDATE tasks SET deleted=0 WHERE id=?1", [&id])?;
                anyhow::ensure!(changed == 1, "deleted task no longer exists locally");
                let mut task = snapshot.clone();
                task.id = id;
                task.parent_id = task
                    .parent_id
                    .as_deref()
                    .map(|parent| {
                        resolve_task_id_from(&tx, parent)
                            .map(|resolved| resolved.unwrap_or_else(|| parent.to_owned()))
                    })
                    .transpose()?;
                let pending_creation = has_queued_operation(&tx, &task.id, &["quick_add"])?;
                if task.id.starts_with("local:") && !pending_creation {
                    let project_id = resolve_project_id_from(&tx, &task.project_id)?
                        .unwrap_or_else(|| task.project_id.clone());
                    let project = project_from(&tx, &project_id)?
                        .context("restored task project no longer exists")?;
                    queue(
                        &tx,
                        &task.id,
                        Operation::QuickAdd {
                            expression: task.content.clone(),
                            description: task.description.clone(),
                            project_id,
                            project_name: project.name,
                            parent_id: task.parent_id.clone(),
                            target_order: Some(task.child_order),
                            placement: Some(Placement::Index(task.child_order)),
                        },
                    )?;
                    queue(
                        &tx,
                        &task.id,
                        Operation::RestoreDue {
                            due: task.due.clone(),
                        },
                    )?;
                    queue(
                        &tx,
                        &task.id,
                        Operation::UpdateLabels {
                            labels: task.labels.clone(),
                        },
                    )?;
                    queue(
                        &tx,
                        &task.id,
                        Operation::UpdatePriority {
                            priority: task.priority,
                        },
                    )?;
                    if task.responsible_uid.is_some() {
                        queue(
                            &tx,
                            &task.id,
                            Operation::UpdateAssignee {
                                responsible_uid: task.responsible_uid.clone(),
                            },
                        )?;
                    }
                    if task.checked {
                        queue(
                            &tx,
                            &task.id,
                            Operation::RestoreCompletion { completed: true },
                        )?;
                    }
                }
                restored.push(task);
            }
            for task in &restored {
                if !task.checked {
                    order_storage::local_position(
                        &tx,
                        Some(&task.id),
                        &order_storage::task_scope(task),
                        task.child_order,
                    )?;
                }
            }
            tx.commit()?;
            return Ok(restored);
        }

        // The delete may already have reached Todoist. Recreate the complete
        // tree locally and queue creation before the exact metadata updates.
        let mut restored = Vec::with_capacity(snapshots.len());
        let mut remapped = HashMap::<String, String>::new();
        let mut completed = Vec::new();
        for snapshot in snapshots {
            let project_id = resolve_project_id_from(&tx, &snapshot.project_id)?
                .unwrap_or_else(|| snapshot.project_id.clone());
            let project =
                project_from(&tx, &project_id)?.context("deleted task project no longer exists")?;
            let parent_id = snapshot.parent_id.as_deref().map(|parent| {
                remapped.get(parent).cloned().unwrap_or_else(|| {
                    resolve_task_id_from(&tx, parent)
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| parent.to_owned())
                })
            });
            let id = format!("local:{}", Uuid::new_v4());
            tx.execute(
                "INSERT INTO tasks(id,project_id,parent_id,content,description,labels_json,due_json,
                                   priority,child_order,checked,deleted,assignee_name,section_id)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0,?11,?12)",
                params![
                    id,
                    project_id,
                    parent_id,
                    snapshot.content,
                    snapshot.description,
                    serde_json::to_string(&snapshot.labels)?,
                    snapshot.due.as_ref().map(serde_json::to_string).transpose()?,
                    snapshot.priority,
                    snapshot.child_order,
                    snapshot.checked,
                    snapshot.assignee,
                    snapshot.section_id,
                ],
            )?;
            queue(
                &tx,
                &id,
                Operation::QuickAdd {
                    expression: snapshot.content.clone(),
                    description: snapshot.description.clone(),
                    project_id: project.id.clone(),
                    project_name: project.name,
                    parent_id: parent_id.clone(),
                    // Position only after the final project/section move. A
                    // move can allocate a new server key even within a project.
                    target_order: None,
                    placement: None,
                },
            )?;
            if parent_id.is_none() {
                queue(
                    &tx,
                    &id,
                    Operation::MoveTask {
                        project_id: project.id.clone(),
                    },
                )?;
            }
            if snapshot.section_id.is_some() {
                queue(
                    &tx,
                    &id,
                    Operation::MoveTaskParent {
                        parent_id: parent_id.clone(),
                        project_id: project_id.clone(),
                        section_id: snapshot.section_id.clone(),
                    },
                )?;
            }
            order_storage::queue_plan(
                &tx,
                &id,
                OrderScope::Tasks {
                    project_id: project_id.clone(),
                    parent_id: parent_id.clone(),
                    section_id: snapshot.section_id.clone(),
                },
                vec![TaskOrder {
                    id: id.clone(),
                    child_order: snapshot.child_order,
                }],
                false,
            )?;
            queue(
                &tx,
                &id,
                Operation::UpdateTask {
                    content: snapshot.content.clone(),
                    description: snapshot.description.clone(),
                },
            )?;
            queue(
                &tx,
                &id,
                Operation::RestoreDue {
                    due: snapshot.due.clone(),
                },
            )?;
            {
                queue(
                    &tx,
                    &id,
                    Operation::UpdateLabels {
                        labels: snapshot.labels.clone(),
                    },
                )?;
            }
            queue(
                &tx,
                &id,
                Operation::UpdatePriority {
                    priority: snapshot.priority,
                },
            )?;
            if snapshot.checked {
                completed.push(id.clone());
            }
            let old_id =
                resolve_task_id_from(&tx, &snapshot.id)?.unwrap_or_else(|| snapshot.id.clone());
            let responsible_uid = snapshot.responsible_uid.clone();
            tx.execute(
                "UPDATE tasks SET responsible_uid=?2 WHERE id=?1",
                params![id, responsible_uid],
            )?;
            queue(&tx, &id, Operation::UpdateAssignee { responsible_uid })?;
            tx.execute(
                "INSERT INTO task_id_aliases(old_id,new_id,rewrite_pending) VALUES(?1,?2,0) ON CONFLICT(old_id) DO UPDATE SET new_id=excluded.new_id,rewrite_pending=0",
                params![old_id, id],
            )?;
            let mut task = snapshot.clone();
            task.id.clone_from(&id);
            task.project_id = project_id;
            task.parent_id = parent_id;
            remapped.insert(snapshot.id.clone(), id);
            restored.push(task);
        }
        for task in &restored {
            if !task.checked {
                order_storage::local_position(
                    &tx,
                    Some(&task.id),
                    &order_storage::task_scope(task),
                    task.child_order,
                )?;
            }
        }
        // Attach every child before archiving its parent on the server.
        for id in completed.into_iter().rev() {
            queue(&tx, &id, Operation::RestoreCompletion { completed: true })?;
        }
        tx.commit()?;
        Ok(restored)
    }

    pub fn toggle_space(&self, project_id: &str, space: u8) -> Result<(u8, bool)> {
        anyhow::ensure!(
            space < PROJECT_SPACE_COUNT,
            "project space must be between 0 and 9"
        );
        let conn = self.connect()?;
        let project =
            project_from(&conn, project_id)?.context("selected project no longer exists")?;
        anyhow::ensure!(!project.is_inbox, "Inbox cannot be moved");
        let removed = project.space_override == Some(space);
        let override_value = if removed { None } else { Some(space) };
        conn.execute(
            "UPDATE projects SET space_override=?2 WHERE id=?1",
            params![project_id, override_value],
        )?;
        Ok((
            override_value.unwrap_or_else(|| project.default_space()),
            removed,
        ))
    }

    /// Move a project one visible position among projects in the same local
    /// group and with the same Todoist parent. The complete sibling order is
    /// rewritten so projects hidden by another group retain deterministic
    /// positions when they become visible again.
    pub fn move_project(&self, project_id: &str, down: bool) -> Result<bool> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let projects = projects_from(&tx)?;
        let selected = projects
            .iter()
            .find(|project| project.id == project_id)
            .context("selected project no longer exists")?;
        anyhow::ensure!(!selected.is_inbox, "Inbox order is fixed");

        let project_spaces = project_display_spaces(&projects);
        let selected_group = project_display_group(selected, &project_spaces);
        let candidates = projects
            .iter()
            .filter(|project| {
                !project.is_inbox
                    && project.parent_id == selected.parent_id
                    && project.workspace_id == selected.workspace_id
                    && project.folder_id == selected.folder_id
                    && project_display_group(project, &project_spaces) == selected_group
            })
            .collect::<Vec<_>>();
        let Some(position) = candidates
            .iter()
            .position(|project| project.id == selected.id)
        else {
            return Ok(false);
        };
        let target_position = if down {
            position
                .checked_add(1)
                .filter(|position| *position < candidates.len())
        } else {
            position.checked_sub(1)
        };
        let Some(target) = target_position.and_then(|position| candidates.get(position)) else {
            return Ok(false);
        };

        let siblings = projects
            .iter()
            .filter(|project| {
                !project.is_inbox
                    && project.parent_id == selected.parent_id
                    && project.workspace_id == selected.workspace_id
                    && project.folder_id == selected.folder_id
            })
            .collect::<Vec<_>>();
        let mut ordered_ids = siblings
            .iter()
            .map(|project| project.id.clone())
            .collect::<Vec<_>>();
        let selected_position = ordered_ids
            .iter()
            .position(|id| id == &selected.id)
            .context("selected project is missing from its sibling order")?;
        let target_position = ordered_ids
            .iter()
            .position(|id| id == &target.id)
            .context("target project is missing from its sibling order")?;
        ordered_ids.swap(selected_position, target_position);

        for (position, id) in ordered_ids.iter().enumerate() {
            tx.execute(
                "UPDATE projects SET child_order=?2 WHERE id=?1",
                params![id, siblings[position].child_order],
            )?;
        }
        let scope = order_storage::project_scope(selected);
        let order = projects_from(&tx)?
            .into_iter()
            .filter(|project| {
                !project.is_inbox
                    && project.parent_id == selected.parent_id
                    && project.workspace_id == selected.workspace_id
                    && project.folder_id == selected.folder_id
            })
            .map(|project| TaskOrder {
                id: project.id,
                child_order: project.child_order,
            })
            .collect();
        order_storage::queue_plan(&tx, project_id, scope, order, true)?;
        tx.commit()?;
        Ok(true)
    }

    /// Swap two active sibling tasks and persist the resulting complete
    /// sibling order. Including siblings that are currently hidden by a view
    /// or filter keeps their later position deterministic.
    pub fn reorder_task(&self, task_id: &str, target_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let task_id = resolve_task_id_from(&conn, task_id)?.unwrap_or_else(|| task_id.to_owned());
        let target_id =
            resolve_task_id_from(&conn, target_id)?.unwrap_or_else(|| target_id.to_owned());
        let tx = conn.unchecked_transaction()?;
        let selected = task_from(&tx, &task_id)?.context("selected task no longer exists")?;
        let target = task_from(&tx, &target_id)?.context("target task no longer exists")?;
        anyhow::ensure!(
            !selected.checked && !target.checked,
            "completed tasks cannot be reordered"
        );
        anyhow::ensure!(
            selected.project_id == target.project_id
                && selected.parent_id == target.parent_id
                && selected.section_id == target.section_id,
            "tasks can only be reordered among siblings"
        );

        let sql = if selected.parent_id.is_some() {
            "SELECT id FROM tasks
             WHERE project_id=?1 AND parent_id=?2 AND section_id IS ?3 AND checked=0 AND deleted=0
             ORDER BY child_order,id"
        } else {
            "SELECT id FROM tasks
             WHERE project_id=?1 AND parent_id IS NULL AND section_id IS ?3 AND checked=0 AND deleted=0
             ORDER BY child_order,id"
        };
        let mut ordered_ids = {
            let mut stmt = tx.prepare(sql)?;
            if let Some(parent_id) = selected.parent_id.as_deref() {
                stmt.query_map(
                    params![selected.project_id, parent_id, selected.section_id],
                    |row| row.get(0),
                )?
                .collect::<rusqlite::Result<Vec<String>>>()?
            } else {
                stmt.query_map(
                    params![
                        selected.project_id,
                        Option::<String>::None,
                        selected.section_id
                    ],
                    |row| row.get(0),
                )?
                .collect::<rusqlite::Result<Vec<String>>>()?
            }
        };
        let selected_position = ordered_ids
            .iter()
            .position(|id| id == &task_id)
            .context("selected task is missing from its sibling order")?;
        let target_position = ordered_ids
            .iter()
            .position(|id| id == &target_id)
            .context("target task is missing from its sibling order")?;
        ordered_ids.swap(selected_position, target_position);

        let mut order = Vec::with_capacity(ordered_ids.len());
        for (child_order, id) in ordered_ids.iter().enumerate() {
            let child_order = child_order as i64;
            tx.execute(
                "UPDATE tasks SET child_order=?2 WHERE id=?1",
                params![id, child_order],
            )?;
            order.push(TaskOrder {
                id: id.clone(),
                child_order,
            });
        }
        order_storage::queue_plan(
            &tx,
            &task_id,
            order_storage::task_scope(&selected),
            order,
            true,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn toggle_project_hidden(&self, project_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let project =
            project_from(&conn, project_id)?.context("selected project no longer exists")?;
        let is_hidden = !project.is_hidden;
        conn.execute(
            "UPDATE projects SET is_hidden=?2 WHERE id=?1",
            params![project_id, is_hidden],
        )?;
        Ok(is_hidden)
    }

    pub fn toggle_navigation_hidden(&self, nav: &NavId) -> Result<bool> {
        if let NavId::Project(id) = nav {
            return self.toggle_project_hidden(id);
        }
        let (kind, id) = match nav {
            NavId::Filter(id) => ("filter", id.as_str()),
            NavId::Today => ("view", "today"),
            NavId::Upcoming => ("view", "upcoming"),
            NavId::Project(_) => unreachable!(),
        };
        let conn = self.connect()?;
        let was_hidden = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM hidden_navigation WHERE kind=?1 AND id=?2)",
            params![kind, id],
            |row| row.get::<_, bool>(0),
        )?;
        if was_hidden {
            conn.execute(
                "DELETE FROM hidden_navigation WHERE kind=?1 AND id=?2",
                params![kind, id],
            )?;
        } else {
            conn.execute(
                "INSERT INTO hidden_navigation(kind,id) VALUES(?1,?2)",
                params![kind, id],
            )?;
        }
        Ok(!was_hidden)
    }

    #[cfg(test)]
    pub fn outbox(&self) -> Result<Vec<OutboxEntry>> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare("SELECT seq,uuid,entity_id,payload,checkpoint FROM outbox ORDER BY seq")?;
        let rows = stmt.query_map([], row_to_outbox)?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    #[cfg(test)]
    pub fn next_outbox(&self) -> Result<Option<OutboxEntry>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT seq,uuid,entity_id,payload,checkpoint FROM outbox ORDER BY seq LIMIT 1",
                [],
                row_to_outbox,
            )
            .optional()?)
    }

    pub fn outbox_len(&self) -> Result<usize> {
        let count: i64 = self
            .connect()?
            .query_row("SELECT COUNT(*) FROM outbox", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    pub fn claim_next_outbox(&self) -> Result<Option<OutboxEntry>> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let entry = tx
            .query_row(
                &format!("SELECT seq,uuid,entity_id,payload,checkpoint FROM outbox o WHERE {READY_OUTBOX} ORDER BY seq LIMIT 1"),
                [],
                row_to_outbox,
            )
            .optional()?;
        if let Some(entry) = &entry {
            tx.execute(
                "UPDATE outbox SET checkpoint=json_set(CASE WHEN checkpoint='null' THEN '{}' ELSE checkpoint END,'$.key_migration',json('true')) WHERE seq=?1 AND claimed=0",
                [entry.seq],
            )?;
            tx.execute("UPDATE outbox SET claimed=1 WHERE seq=?1", [entry.seq])?;
        }
        let entry = entry
            .map(|mut entry| -> Result<_> {
                entry.checkpoint = serde_json::from_str(&tx.query_row(
                    "SELECT checkpoint FROM outbox WHERE seq=?1",
                    [entry.seq],
                    |row| row.get::<_, String>(0),
                )?)?;
                Ok(entry)
            })
            .transpose()?;
        tx.commit()?;
        Ok(entry)
    }

    pub fn has_uploadable_changes(&self) -> Result<bool> {
        Ok(self.connect()?.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM outbox o WHERE {READY_OUTBOX})"),
            [],
            |row| row.get(0),
        )?)
    }

    pub fn save_checkpoint(&self, seq: i64, checkpoint: &serde_json::Value) -> Result<()> {
        self.connect()?.execute(
            "UPDATE outbox SET checkpoint=?2 WHERE seq=?1",
            params![seq, serde_json::to_string(checkpoint)?],
        )?;
        Ok(())
    }

    pub fn task_follow_up_operations(&self, id: &str, seq: i64) -> Result<Vec<Operation>> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare("SELECT payload FROM outbox WHERE entity_id=?1 AND seq>?2 ORDER BY seq")?;
        let rows = stmt.query_map(params![id, seq], |row| row.get::<_, String>(0))?;
        rows.map(|payload| Ok(serde_json::from_str(&payload?)?))
            .collect()
    }

    pub fn fail_outbox(&self, seq: i64, message: &str) -> Result<()> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let entry = tx
            .query_row(
                "SELECT seq,uuid,entity_id,payload,checkpoint FROM outbox WHERE seq=?1",
                [seq],
                row_to_outbox,
            )
            .optional()?;
        if let Some(entry) = entry {
            let rejected_move = matches!(
                &entry.operation,
                Operation::MoveTask { .. } | Operation::MoveTaskParent { .. }
            );
            // Absolute single-field writes whose newest queued value supersedes
            // a confirmed rejection of the same field.
            let rejected_field_write = match &entry.operation {
                Operation::UpdateAssignee { .. } => Some("update_assignee"),
                Operation::UpdatePriority { .. } => Some("update_priority"),
                Operation::RenameTask { .. } => Some("rename_task"),
                _ => None,
            };
            let mut checkpoint = if entry.checkpoint.is_object() {
                entry.checkpoint
            } else {
                serde_json::json!({})
            };
            checkpoint["rejected"] = serde_json::json!(true);
            if let Operation::QuickEdit { delete_uuid, .. } = entry.operation
                && checkpoint["cleanup"] != true
                && checkpoint["cleanup_queued"] != true
                && let Some(parser_id) = checkpoint
                    .pointer("/parsed/id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            {
                tx.execute(
                    "INSERT OR IGNORE INTO outbox(uuid,entity_id,payload) VALUES(?1,?2,?3)",
                    params![
                        delete_uuid,
                        parser_id,
                        serde_json::to_string(&Operation::DeleteTask)?
                    ],
                )?;
                tx.execute("UPDATE tasks SET deleted=1 WHERE id=?1", [parser_id])?;
                checkpoint["cleanup_queued"] = serde_json::json!(true);
            }
            tx.execute(
                "UPDATE outbox SET error=?2,checkpoint=?3 WHERE seq=?1",
                params![seq, message, serde_json::to_string(&checkpoint)?],
            )?;
            // Corrections queued while this request was in flight become safe
            // to unblock only once the original move is definitely rejected.
            if rejected_move
                && has_queued_operation_after(&tx, &entry.entity_id, seq, &TASK_MOVE_KINDS)?
            {
                supersede_rejected_task_moves(&tx, &entry.entity_id)?;
            }
            if let Some(kind) = rejected_field_write
                && has_queued_operation_after(&tx, &entry.entity_id, seq, &[kind])?
            {
                // Discard only this confirmed rejection; newer values for the
                // same field and unrelated failed operations remain intact.
                tx.execute("DELETE FROM outbox WHERE seq=?1", [seq])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn outbox_error(&self) -> Result<Option<String>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT error FROM outbox WHERE error IS NOT NULL ORDER BY seq LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn retry_failed_operations(&self) -> Result<()> {
        self.connect()?
            .execute("UPDATE outbox SET error=NULL", [])?;
        Ok(())
    }

    pub fn task_including_deleted(&self, id: &str) -> Result<Option<Task>> {
        let conn = self.connect()?;
        task_from_including_deleted(&conn, id)
    }

    pub fn task_is_deleted(&self, id: &str) -> Result<bool> {
        Ok(self
            .connect()?
            .query_row("SELECT deleted FROM tasks WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()?
            .unwrap_or(true))
    }

    pub fn cancel_rejected_creation(&self, id: &str) -> Result<()> {
        self.connect()?
            .execute("DELETE FROM outbox WHERE entity_id=?1 AND json_extract(payload,'$.kind')<>'delete_task'", [id])?;
        Ok(())
    }

    pub fn finish_local_delete(&self, entry: &OutboxEntry) -> Result<()> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let ids = tx
            .prepare(
                "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT t.id FROM tasks t JOIN tree ON t.parent_id=tree.id)
            SELECT id FROM tree WHERE id NOT LIKE 'local:%'",
            )?
            .query_map([&entry.entity_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            queue(&tx, &id, Operation::DeleteTask)?;
        }
        tx.execute("DELETE FROM outbox WHERE seq=?1", [entry.seq])?;
        tx.commit()?;
        Ok(())
    }

    pub fn finish_outbox(&self, seq: i64) -> Result<()> {
        self.connect()?
            .execute("DELETE FROM outbox WHERE seq=?1", [seq])?;
        Ok(())
    }

    pub fn replace_task_id(&self, old_id: &str, task: &RemoteTask) -> Result<()> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let add_seq: i64 = tx.query_row(
            "SELECT COALESCE(MIN(seq),0) FROM outbox WHERE entity_id=?1",
            [old_id],
            |row| row.get(0),
        )?;
        let current = task_from_including_deleted(&tx, old_id)?
            .context("created task no longer exists locally")?;
        let assignee_name = if let Some(id) = task.responsible_uid.as_ref() {
            tx.query_row(
                "SELECT full_name FROM collaborators WHERE id=?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        } else {
            None
        };
        let locally_deleted: bool =
            tx.query_row("SELECT deleted FROM tasks WHERE id=?1", [old_id], |row| {
                row.get(0)
            })?;
        let mut updated = Task {
            id: task.id.clone(),
            project_id: task.project_id.clone(),
            parent_id: task.parent_id.clone(),
            content: task.content.clone(),
            description: task.description.clone(),
            labels: task.labels.clone(),
            due: task.due.clone(),
            priority: task.priority,
            child_order: task.child_order,
            checked: task.checked || task.is_completed,
            assignee: assignee_name.clone(),
            responsible_uid: task.responsible_uid.clone(),
            section_id: self
                .task_order_section(&task.id)
                .unwrap_or_else(|_| current.section_id.clone()),
        };
        preserve_pending_task_fields(&tx, old_id, add_seq, &current, &mut updated)?;
        let assignee = &["update_assignee"];
        let pending_assignee = has_queued_operation_after(&tx, old_id, add_seq, assignee)?;
        let responsible_uid = if pending_assignee {
            tx.query_row(
                "SELECT responsible_uid FROM tasks WHERE id=?1",
                [old_id],
                |row| row.get::<_, Option<String>>(0),
            )?
        } else {
            task.responsible_uid.clone()
        };
        {
            tx.execute(
                "UPDATE OR REPLACE tasks SET id=?2,project_id=?3,content=?4,description=?5,labels_json=?6,
             due_json=?7,priority=?8,child_order=?9,checked=?10,deleted=?11,parent_id=?12,
             responsible_uid=?13,assignee_name=?14,section_id=?15 WHERE id=?1",
                params![
                    old_id,
                    task.id,
                    updated.project_id,
                    updated.content,
                    updated.description,
                    serde_json::to_string(&updated.labels)?,
                    updated.due.as_ref().map(serde_json::to_string).transpose()?,
                    updated.priority,
                    updated.child_order,
                    updated.checked,
                    locally_deleted,
                    updated.parent_id,
                    responsible_uid,
                    updated.assignee,
                    updated.section_id
                ],
            )?;
        }
        remap_task_id(&tx, old_id, &task.id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn map_created_task_id(&self, old_id: &str, new_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        remap_task_id(&tx, old_id, new_id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn replace_filter_id(&self, old_id: &str, new_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE filters SET id=?2 WHERE id=?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "UPDATE filter_tasks SET filter_id=?2 WHERE filter_id=?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "UPDATE hidden_navigation SET id=?2 WHERE kind='filter' AND id=?1",
            params![old_id, new_id],
        )?;
        remap_view_preference(&tx, "filter", old_id, new_id)?;
        tx.execute(
            "UPDATE outbox SET entity_id=?2 WHERE entity_id=?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "INSERT INTO filter_id_aliases(old_id,new_id) VALUES(?1,?2)
             ON CONFLICT(old_id) DO UPDATE SET new_id=excluded.new_id",
            params![old_id, new_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn replace_project_id(&self, old_id: &str, new_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE projects SET id=?2 WHERE id=?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "UPDATE projects SET parent_id=?2 WHERE parent_id=?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "UPDATE tasks SET project_id=?2 WHERE project_id=?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "UPDATE outbox SET entity_id=?2 WHERE entity_id=?1",
            params![old_id, new_id],
        )?;
        rewrite_project_references(&tx, old_id, new_id)?;
        order_storage::remap(&tx, old_id, new_id, true)?;
        tx.execute(
            "INSERT INTO project_id_aliases(old_id,new_id) VALUES(?1,?2)
             ON CONFLICT(old_id) DO UPDATE SET new_id=excluded.new_id",
            params![old_id, new_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn resolve_task_id(&self, id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        resolve_task_id_from(&conn, id)
    }

    pub fn resolve_sync_task_id(&self, id: &str) -> Result<String> {
        let conn = self.connect()?;
        let mut current = id.to_owned();
        let mut seen = HashSet::new();
        while seen.insert(current.clone()) {
            let next: Option<String> = conn
                .query_row(
                    "SELECT new_id FROM task_id_aliases WHERE old_id=?1 AND rewrite_pending=1",
                    [&current],
                    |row| row.get(0),
                )
                .optional()?;
            match next {
                Some(next) if next != current => current = next,
                _ => break,
            }
        }
        Ok(current)
    }

    pub fn sync_token(&self) -> Result<String> {
        Ok(self.meta("sync_token")?.unwrap_or_else(|| "*".into()))
    }

    pub fn associate_account(&self, user_id: &str, inbox_id: Option<&str>) -> Result<()> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        if let Some(previous) = meta_from(&tx, "account_id")? {
            anyhow::ensure!(
                previous == user_id,
                "This database belongs to another Todoist account; select a separate database with TODOIST_TUI_DB_PATH"
            );
        } else {
            let old_inbox: Option<String> = tx
                .query_row(
                    "SELECT id FROM projects WHERE is_inbox=1 AND deleted=0 AND id<>'inbox'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            anyhow::ensure!(
                old_inbox.as_deref().is_none_or(|id| Some(id) == inbox_id),
                "Could not verify this cache belongs to the Todoist account; select a separate database with TODOIST_TUI_DB_PATH"
            );
        }
        tx.execute("INSERT INTO meta(key,value) VALUES('account_id',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [user_id])?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub fn set_sync_token(&self, token: &str) -> Result<()> {
        self.set_meta("sync_token", token)
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        meta_from(&conn, key)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.connect()?
            .execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key, value])?;
        Ok(())
    }

    pub fn task_view_preferences(&self) -> Result<TaskViewPreferences> {
        let conn = self.connect()?;
        let defaults = TaskViewPreferences::default();
        Ok(TaskViewPreferences {
            group_by_label: meta_from(&conn, "task_view_group_by_label")?
                .and_then(|value| parse_bool(&value))
                .unwrap_or(defaults.group_by_label),
        })
    }

    pub fn set_task_view_preferences(&self, preferences: TaskViewPreferences) -> Result<()> {
        let conn = self.connect()?;
        let transaction = conn.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params!["task_view_group_by_label", if preferences.group_by_label { "true" } else { "false" }],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn completed_task_visibility(&self) -> Result<HashMap<NavId, bool>> {
        let conn = self.connect()?;
        let rows = conn
            .prepare("SELECT kind,id,show_completed FROM view_preferences")?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(kind, id, show)| Ok((view_preference_nav(&kind, &id)?, show)))
            .collect()
    }

    pub fn alphabetical_sort_preferences(&self) -> Result<HashMap<NavId, bool>> {
        let conn = self.connect()?;
        let rows = conn
            .prepare("SELECT kind,id,sort_alphabetically FROM view_preferences")?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(kind, id, sorted)| Ok((view_preference_nav(&kind, &id)?, sorted)))
            .collect()
    }

    pub fn set_completed_task_visibility(&self, nav: &NavId, show_completed: bool) -> Result<()> {
        self.set_view_preference(nav, "show_completed", show_completed)
    }

    pub fn set_alphabetical_sort(&self, nav: &NavId, sorted: bool) -> Result<()> {
        self.set_view_preference(nav, "sort_alphabetically", sorted)
    }

    fn set_view_preference(&self, nav: &NavId, column: &str, value: bool) -> Result<()> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let nav = match nav {
            NavId::Project(id) => {
                NavId::Project(resolve_project_id_from(&tx, id)?.unwrap_or_else(|| id.clone()))
            }
            NavId::Filter(id) => {
                NavId::Filter(resolve_filter_id_from(&tx, id)?.unwrap_or_else(|| id.clone()))
            }
            nav => nav.clone(),
        };
        let (kind, id) = view_preference_key(&nav);
        let sql = match column {
            "show_completed" => {
                "INSERT INTO view_preferences(kind,id,show_completed,sort_alphabetically) VALUES(?1,?2,?3,0) ON CONFLICT(kind,id) DO UPDATE SET show_completed=excluded.show_completed"
            }
            "sort_alphabetically" => {
                "INSERT INTO view_preferences(kind,id,show_completed,sort_alphabetically) VALUES(?1,?2,0,?3) ON CONFLICT(kind,id) DO UPDATE SET sort_alphabetically=excluded.sort_alphabetically"
            }
            _ => unreachable!("unsupported view preference column"),
        };
        tx.execute(sql, params![kind, id, value])?;
        tx.commit()?;
        Ok(())
    }

    pub fn merge_collaborators(&self, collaborators: &[RemoteCollaborator]) -> Result<()> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        for collaborator in collaborators {
            tx.execute(
                "INSERT INTO collaborators(id,full_name) VALUES(?1,?2)
                 ON CONFLICT(id) DO UPDATE SET full_name=excluded.full_name",
                params![collaborator.id, collaborator.full_name],
            )?;
            tx.execute(
                "UPDATE tasks SET assignee_name=?2 WHERE responsible_uid=?1",
                params![collaborator.id, collaborator.full_name],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn merge_collaborator_states(
        &self,
        states: &[RemoteCollaboratorState],
        full: bool,
    ) -> Result<()> {
        let conn = self.connect()?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        if full {
            tx.execute("DELETE FROM project_collaborators", [])?;
        }
        for state in states {
            if state.is_deleted || state.state != "active" {
                tx.execute(
                    "DELETE FROM project_collaborators WHERE project_id=?1 AND user_id=?2",
                    params![state.project_id, state.user_id],
                )?;
            } else {
                tx.execute(
                    "INSERT OR IGNORE INTO project_collaborators(project_id,user_id) VALUES(?1,?2)",
                    params![state.project_id, state.user_id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub fn merge_remote(
        &self,
        projects: &[RemoteProject],
        tasks: &[RemoteTask],
        labels: &[RemoteLabel],
        filters: &[RemoteFilter],
    ) -> Result<()> {
        self.merge_order_metadata(&serde_json::json!({
            "projects":projects.iter().map(|project|serde_json::json!({"id":project.id,"parent_id":project.parent_id,"workspace_id":project.workspace_id,"child_order":project.child_order,"is_deleted":project.is_deleted,"is_archived":project.is_archived,"is_inbox_project":project.is_inbox_project})).collect::<Vec<_>>(),
            "items":tasks,
            "filters":filters.iter().map(|filter|serde_json::json!({"id":filter.id,"workspace_id":filter.workspace_id,"item_order":filter.item_order,"is_deleted":filter.is_deleted})).collect::<Vec<_>>()
        }),false)?;
        self.merge_remote_snapshot(projects, tasks, labels, filters, false, None)
    }

    pub fn merge_remote_snapshot(
        &self,
        projects: &[RemoteProject],
        tasks: &[RemoteTask],
        labels: &[RemoteLabel],
        filters: &[RemoteFilter],
        full: bool,
        sync_token: Option<&str>,
    ) -> Result<()> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let collaborator_names = collaborator_names(&tx)?;
        let (pending_tasks, pending_filters, pending_projects) = pending_entity_ids(&tx)?;
        let protected_order = order_storage::protected_ordinals(&tx)?;
        let mut transferred_inbox_hidden = None;
        if let Some(remote_inbox) = projects
            .iter()
            .find(|p| p.is_inbox_project && !p.is_deleted && !p.is_archived)
        {
            let old_inbox: Option<(String, bool)> = tx
                .query_row(
                    "SELECT id,is_hidden FROM projects WHERE is_inbox=1 AND deleted=0 LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((old, is_hidden)) = old_inbox.filter(|(old, _)| old != &remote_inbox.id) {
                tx.execute(
                    "UPDATE tasks SET project_id=?2 WHERE project_id=?1",
                    params![old, remote_inbox.id],
                )?;
                tx.execute("DELETE FROM projects WHERE id=?1", [&old])?;
                rewrite_project_references(&tx, &old, &remote_inbox.id)?;
                order_storage::remap(&tx, &old, &remote_inbox.id, true)?;
                tx.execute(
                    "INSERT INTO project_id_aliases(old_id,new_id) VALUES(?1,?2) ON CONFLICT(old_id) DO UPDATE SET new_id=excluded.new_id",
                    params![old, remote_inbox.id],
                )?;
                transferred_inbox_hidden = Some((remote_inbox.id.as_str(), is_hidden));
            }
        }
        if full {
            for (table, remote_ids, pending) in [
                (
                    "projects",
                    projects
                        .iter()
                        .map(|item| item.id.as_str())
                        .collect::<HashSet<_>>(),
                    &pending_projects,
                ),
                (
                    "tasks",
                    tasks.iter().map(|item| item.id.as_str()).collect(),
                    &pending_tasks,
                ),
                (
                    "filters",
                    filters.iter().map(|item| item.id.as_str()).collect(),
                    &pending_filters,
                ),
                (
                    "labels",
                    labels.iter().map(|item| item.id.as_str()).collect(),
                    &HashSet::new(),
                ),
            ] {
                let sql = format!(
                    "SELECT id FROM {table} WHERE deleted=0{}",
                    if table == "tasks" {
                        " AND checked=0"
                    } else {
                        ""
                    }
                );
                let ids = tx
                    .prepare(&sql)?
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for id in ids {
                    if !id.starts_with("local:")
                        && id != INBOX_LOCAL_ID
                        && !remote_ids.contains(id.as_str())
                        && !pending.contains(&id)
                    {
                        tx.execute(
                            &format!(
                                "UPDATE {table} SET deleted=1{} WHERE id=?1",
                                if table == "tasks" { ",checked=1" } else { "" }
                            ),
                            [id],
                        )?;
                    }
                }
            }
        }
        for p in projects {
            if pending_projects.contains(&p.id) {
                continue;
            }
            let inbox = p.is_inbox_project;
            tx.execute(
                "INSERT INTO projects(id,name,parent_id,child_order,workspace_id,is_inbox,is_shared,can_assign,deleted)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
                 ON CONFLICT(id) DO UPDATE SET name=excluded.name,parent_id=excluded.parent_id,
                  child_order=CASE WHEN ?10 THEN projects.child_order ELSE excluded.child_order END,workspace_id=excluded.workspace_id,is_inbox=excluded.is_inbox,
                 is_shared=excluded.is_shared,can_assign=excluded.can_assign,deleted=excluded.deleted",
                params![
                    p.id,
                    p.name,
                    p.parent_id,
                    p.child_order,
                    p.workspace_id,
                    inbox,
                    p.shared,
                    p.can_assign_tasks,
                    p.is_deleted || p.is_archived,
                    protected_order.contains(&p.id)
                ],
            )?;
        }
        if let Some((remote_inbox_id, is_hidden)) = transferred_inbox_hidden {
            tx.execute(
                "UPDATE projects SET is_hidden=?2 WHERE id=?1",
                params![remote_inbox_id, is_hidden],
            )?;
        }
        for task in tasks {
            if pending_tasks.contains(&task.id) {
                continue;
            }
            let assignee_name = task
                .responsible_uid
                .as_ref()
                .and_then(|id| collaborator_names.get(id))
                .cloned();
            let due = reconciled_due(&tx, &task.id, task.due.as_ref())?;
            tx.execute(
                "INSERT INTO tasks(id,project_id,content,description,labels_json,due_json,priority,child_order,checked,deleted,parent_id,responsible_uid,assignee_name)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
                 ON CONFLICT(id) DO UPDATE SET project_id=excluded.project_id,content=excluded.content,
                 description=excluded.description,labels_json=excluded.labels_json,due_json=excluded.due_json,
                  priority=excluded.priority,child_order=CASE WHEN ?14 OR (tasks.checked=1 AND excluded.checked=1) THEN tasks.child_order ELSE excluded.child_order END,checked=excluded.checked,
                 deleted=excluded.deleted,parent_id=excluded.parent_id,
                 responsible_uid=excluded.responsible_uid,assignee_name=excluded.assignee_name",
                params![
                    task.id,
                    task.project_id,
                    task.content,
                    task.description,
                    serde_json::to_string(&task.labels)?,
                    due.as_ref().map(serde_json::to_string).transpose()?,
                    task.priority,
                    task.child_order,
                    task.checked || task.is_completed,
                    task.is_deleted,
                    task.parent_id,
                    task.responsible_uid,
                    assignee_name,
                    protected_order.contains(&task.id)
                ],
            )?;
        }
        for label in labels {
            tx.execute(
                "INSERT INTO labels(id,name,item_order,deleted) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(id) DO UPDATE SET name=excluded.name,item_order=excluded.item_order,deleted=excluded.deleted",
                params![label.id, label.name, label.item_order, label.is_deleted],
            )?;
        }
        for filter in filters {
            if pending_filters.contains(&filter.id) {
                continue;
            }
            tx.execute(
                "INSERT INTO filters(id,name,query,item_order,is_favorite,workspace_id,is_frozen,deleted)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(id) DO UPDATE SET name=excluded.name,query=excluded.query,item_order=excluded.item_order,
                 is_favorite=excluded.is_favorite,workspace_id=excluded.workspace_id,
                 is_frozen=excluded.is_frozen,deleted=excluded.deleted",
                params![
                    filter.id,
                    filter.name,
                    filter.query,
                    filter.item_order,
                    filter.is_favorite,
                    filter.workspace_id,
                    filter.is_frozen,
                    filter.is_deleted
                ],
            )?;
            if !filter.is_favorite || filter.is_deleted {
                tx.execute("DELETE FROM filter_tasks WHERE filter_id=?1", [&filter.id])?;
            }
        }
        order_storage::hydrate(&tx)?;
        order_storage::reconcile(&tx)?;
        if let Some(token) = sync_token {
            tx.execute("INSERT INTO meta(key,value) VALUES('sync_token',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [token])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn merge_completed_tasks(&self, tasks: &[RemoteTask]) -> Result<()> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let collaborator_names = collaborator_names(&tx)?;
        let pending = pending_entity_ids(&tx)?.0;
        for task in tasks {
            if pending.contains(&task.id) {
                continue;
            }
            // Completed history can contain an earlier occurrence of a task
            // that is currently active (notably recurring tasks). Never let
            // archival history overwrite an active or locally pending row.
            let assignee_name = task
                .responsible_uid
                .as_ref()
                .and_then(|id| collaborator_names.get(id))
                .cloned();
            let due = reconciled_due(&tx, &task.id, task.due.as_ref())?;
            tx.execute(
                "INSERT INTO tasks(id,project_id,content,description,labels_json,due_json,priority,child_order,checked,deleted,parent_id,responsible_uid,assignee_name)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,1,?9,?10,?11,?12)
                 ON CONFLICT(id) DO UPDATE SET project_id=excluded.project_id,content=excluded.content,
                 description=excluded.description,labels_json=excluded.labels_json,due_json=excluded.due_json,
                  priority=excluded.priority,child_order=tasks.child_order,deleted=excluded.deleted,
                 parent_id=excluded.parent_id,responsible_uid=excluded.responsible_uid,
                 assignee_name=excluded.assignee_name
                 WHERE tasks.checked=1",
                params![
                    task.id,
                    task.project_id,
                    task.content,
                    task.description,
                    serde_json::to_string(&task.labels)?,
                    due.as_ref().map(serde_json::to_string).transpose()?,
                    task.priority,
                    task.child_order,
                    task.is_deleted,
                    task.parent_id,
                    task.responsible_uid,
                    assignee_name
                ],
            )?;
        }
        order_storage::hydrate(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn filter_active_task_count(&self, filter_id: &str) -> Result<usize> {
        let count: i64 = self.connect()?.query_row(
            "SELECT COUNT(*) FROM filter_tasks ft JOIN tasks t ON t.id=ft.task_id WHERE ft.filter_id=?1 AND t.checked=0 AND t.deleted=0",
            [filter_id],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    #[cfg(test)]
    pub fn replace_filter_membership(&self, filter_id: &str, tasks: &[RemoteTask]) -> Result<()> {
        self.replace_filter_membership_checked(filter_id, None, tasks)
            .map(|_| ())
    }

    pub fn replace_filter_membership_for_query(
        &self,
        filter_id: &str,
        query: &str,
        tasks: &[RemoteTask],
    ) -> Result<bool> {
        self.replace_filter_membership_checked(filter_id, Some(query), tasks)
    }

    fn replace_filter_membership_checked(
        &self,
        filter_id: &str,
        expected_query: Option<&str>,
        tasks: &[RemoteTask],
    ) -> Result<bool> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        if let Some(query) = expected_query
            && !filter_from(&tx, filter_id)?
                .is_some_and(|filter| filter.is_favorite && filter.query == query)
        {
            return Ok(false);
        }
        let collaborator_names = collaborator_names(&tx)?;
        let (pending_tasks, _, _) = pending_entity_ids(&tx)?;
        let protected_order = order_storage::protected_ordinals(&tx)?;
        // Refresh active matches while retaining cached membership for tasks
        // completed from this filter, so they remain available in its history.
        // A write can arrive after the worker's yield check: keep memberships
        // of pending tasks/descendants unchanged until that write is uploaded.
        tx.execute(
            "DELETE FROM filter_tasks
             WHERE filter_id=?1 AND task_id NOT IN (SELECT id FROM tasks WHERE checked=1)
               AND task_id NOT IN (SELECT value FROM json_each(?2))",
            params![filter_id, serde_json::to_string(&pending_tasks)?],
        )?;
        for task in tasks {
            if pending_tasks.contains(&task.id) {
                continue;
            }
            let assignee_name = task
                .responsible_uid
                .as_ref()
                .and_then(|id| collaborator_names.get(id))
                .cloned();
            let due = reconciled_due(&tx, &task.id, task.due.as_ref())?;
            tx.execute(
                "INSERT INTO tasks(id,project_id,content,description,labels_json,due_json,priority,child_order,checked,deleted,parent_id,responsible_uid,assignee_name)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
                     ON CONFLICT(id) DO UPDATE SET project_id=excluded.project_id,content=excluded.content,
                     description=excluded.description,labels_json=excluded.labels_json,due_json=excluded.due_json,
                     priority=excluded.priority,child_order=CASE WHEN ?14 THEN tasks.child_order ELSE excluded.child_order END,checked=excluded.checked,
                     deleted=excluded.deleted,parent_id=excluded.parent_id,
                     responsible_uid=excluded.responsible_uid,assignee_name=excluded.assignee_name",
                params![
                    task.id,
                    task.project_id,
                    task.content,
                    task.description,
                    serde_json::to_string(&task.labels)?,
                    due.as_ref().map(serde_json::to_string).transpose()?,
                    task.priority,
                    task.child_order,
                    task.checked || task.is_completed,
                    task.is_deleted,
                    task.parent_id,
                    task.responsible_uid,
                    assignee_name,
                    protected_order.contains(&task.id)
                ],
            )?;
            if !task.checked && !task.is_deleted {
                tx.execute(
                    "INSERT OR IGNORE INTO filter_tasks(filter_id,task_id) VALUES(?1,?2)",
                    params![filter_id, task.id],
                )?;
            }
        }
        order_storage::hydrate(&tx)?;
        order_storage::reconcile(&tx)?;
        tx.commit()?;
        Ok(true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectDisplayGroup {
    Hidden,
    Space(u8),
}

fn project_display_group(
    project: &Project,
    project_spaces: &HashMap<&str, u8>,
) -> ProjectDisplayGroup {
    if project.is_hidden {
        return ProjectDisplayGroup::Hidden;
    }
    ProjectDisplayGroup::Space(project_spaces[project.id.as_str()])
}

fn project_display_spaces(projects: &[Project]) -> HashMap<&str, u8> {
    let by_id = projects
        .iter()
        .map(|project| (project.id.as_str(), project))
        .collect::<HashMap<_, _>>();
    let mut spaces = HashMap::with_capacity(projects.len());
    for project in projects {
        if spaces.contains_key(project.id.as_str()) {
            continue;
        }
        let mut path = Vec::new();
        let mut positions = HashMap::new();
        let mut current = project.id.as_str();
        let space = loop {
            if let Some(space) = spaces.get(current) {
                break *space;
            }
            if let Some(&start) = positions.get(current) {
                // A cycle has no real root. Choose the same stable anchor for
                // every member and descendant, independent of Todoist order.
                let anchor = path[start..].iter().min().expect("non-empty project cycle");
                break by_id[anchor].space();
            }
            positions.insert(current, path.len());
            path.push(current);
            let ancestor = by_id[current];
            match ancestor
                .parent_id
                .as_deref()
                .filter(|parent| by_id.contains_key(parent))
            {
                Some(parent) => current = parent,
                None => {
                    break if ancestor.is_inbox {
                        0
                    } else {
                        ancestor.space()
                    };
                }
            }
        };
        for id in path {
            spaces.insert(id, space);
        }
    }
    spaces
}

fn project_hierarchy_rows(
    projects: &[&Project],
    counts: &HashMap<String, usize>,
    project_spaces: &HashMap<&str, u8>,
) -> Vec<(u8, NavRow)> {
    let visible_ids = projects
        .iter()
        .map(|project| project.id.as_str())
        .collect::<HashSet<_>>();
    let mut visited = HashSet::new();
    let mut rows = Vec::with_capacity(projects.len());

    for project in projects.iter().copied().filter(|project| {
        project
            .parent_id
            .as_deref()
            .is_none_or(|parent| parent == project.id || !visible_ids.contains(parent))
    }) {
        append_project_tree(
            project,
            projects,
            counts,
            project_spaces[project.id.as_str()],
            0,
            &mut visited,
            &mut rows,
        );
    }
    // Malformed remote data must not hide projects. Treat any cycle or otherwise
    // unreachable project as a root while still preventing duplicate rows.
    for project in projects.iter().copied() {
        if !visited.contains(&project.id) {
            append_project_tree(
                project,
                projects,
                counts,
                project_spaces[project.id.as_str()],
                0,
                &mut visited,
                &mut rows,
            );
        }
    }
    rows
}

fn append_project_tree(
    project: &Project,
    projects: &[&Project],
    counts: &HashMap<String, usize>,
    root_space: u8,
    depth: usize,
    visited: &mut HashSet<String>,
    rows: &mut Vec<(u8, NavRow)>,
) {
    if !visited.insert(project.id.clone()) {
        return;
    }
    rows.push((
        root_space,
        NavRow::Item {
            id: NavId::Project(project.id.clone()),
            name: project.name.clone(),
            count: *counts.get(&project.id).unwrap_or(&0),
            is_inbox: false,
            depth,
        },
    ));
    for child in projects
        .iter()
        .copied()
        .filter(|child| child.parent_id.as_deref() == Some(project.id.as_str()))
    {
        append_project_tree(
            child,
            projects,
            counts,
            root_space,
            depth + 1,
            visited,
            rows,
        );
    }
}

fn projects_from(conn: &Connection) -> Result<Vec<Project>> {
    let mut stmt = conn.prepare(
        "SELECT p.id,p.name,p.parent_id,p.child_order,p.workspace_id,p.is_inbox,p.is_shared,p.can_assign,p.space_override,p.is_hidden,p.folder_id
         FROM projects p LEFT JOIN order_meta f ON f.resource='folder' AND f.id=p.folder_id
         WHERE p.deleted=0 ORDER BY COALESCE(p.workspace_id,''),COALESCE(f.rank,p.child_order),p.child_order,p.id",
    )?;
    let rows = stmt.query_map([], row_to_project)?;
    rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
}

fn favorite_filters_from(conn: &Connection) -> Result<Vec<Filter>> {
    filters_from(conn, true)
}

fn filters_from(conn: &Connection, favorites_only: bool) -> Result<Vec<Filter>> {
    let sql = if favorites_only {
        "SELECT id,name,query,item_order,is_favorite,workspace_id,is_frozen FROM filters
         WHERE deleted=0 AND is_favorite=1 ORDER BY item_order,lower(name),id"
    } else {
        "SELECT id,name,query,item_order,is_favorite,workspace_id,is_frozen FROM filters
         WHERE deleted=0 ORDER BY item_order,lower(name),id"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], row_to_filter)?;
    rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
}

fn filter_from(conn: &Connection, id: &str) -> Result<Option<Filter>> {
    Ok(conn
        .query_row(
            "SELECT id,name,query,item_order,is_favorite,workspace_id,is_frozen
             FROM filters WHERE id=?1 AND deleted=0",
            [id],
            row_to_filter,
        )
        .optional()?)
}

fn row_to_filter(row: &rusqlite::Row<'_>) -> rusqlite::Result<Filter> {
    Ok(Filter {
        id: row.get(0)?,
        name: row.get(1)?,
        query: row.get(2)?,
        item_order: row.get(3)?,
        is_favorite: row.get(4)?,
        workspace_id: row.get(5)?,
        is_frozen: row.get(6)?,
    })
}

fn project_from(conn: &Connection, id: &str) -> Result<Option<Project>> {
    Ok(conn
        .query_row(
            "SELECT id,name,parent_id,child_order,workspace_id,is_inbox,is_shared,can_assign,space_override,is_hidden,folder_id
             FROM projects WHERE id=?1 AND deleted=0",
            [id],
            row_to_project,
        )
        .optional()?)
}

fn task_from(conn: &Connection, id: &str) -> Result<Option<Task>> {
    let sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id=?1 AND deleted=0");
    Ok(conn.query_row(&sql, [id], row_to_task).optional()?)
}

fn task_from_including_deleted(conn: &Connection, id: &str) -> Result<Option<Task>> {
    let sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id=?1");
    Ok(conn.query_row(&sql, [id], row_to_task).optional()?)
}

fn preserve_pending_task_fields(
    conn: &Connection,
    id: &str,
    seq: i64,
    local: &Task,
    remote: &mut Task,
) -> Result<()> {
    let mut stmt =
        conn.prepare("SELECT entity_id,payload FROM outbox WHERE seq>?1 ORDER BY seq")?;
    for row in stmt.query_map([seq], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (entity, payload) = row?;
        let operation: Operation = serde_json::from_str(&payload)?;
        if let Operation::OrderResources { plans } = &operation
            && plans.iter().any(|plan| {
                matches!(plan.scope, OrderScope::Tasks { .. })
                    && plan.positions.iter().any(|position| position.id == id)
            })
        {
            remote.child_order = local.child_order;
        }
        if entity != id {
            if let Operation::ReorderTasks { tasks } = &operation
                && tasks.iter().any(|task| task.id == id)
            {
                remote.child_order = local.child_order;
            }
            if matches!(
                operation,
                Operation::MoveTask { .. }
                    | Operation::CompleteTask
                    | Operation::RestoreCompletion { completed: true }
            ) && task_descends_from(conn, id, &entity)?
            {
                if matches!(operation, Operation::MoveTask { .. }) {
                    remote.project_id.clone_from(&local.project_id);
                } else {
                    remote.checked = local.checked;
                }
            }
            if matches!(
                operation,
                Operation::UncompleteTask | Operation::RestoreCompletion { completed: false }
            ) && task_descends_from(conn, &entity, id)?
            {
                remote.checked = local.checked;
            }
            continue;
        }
        match operation {
            Operation::QuickEdit { .. } | Operation::UpdateTask { .. } => {
                remote.content.clone_from(&local.content);
                remote.description.clone_from(&local.description);
            }
            Operation::RenameTask { .. } => remote.content.clone_from(&local.content),
            Operation::UpdateDue { .. }
            | Operation::RestoreDue { .. }
            | Operation::RestoreRecurring { .. } => remote.due.clone_from(&local.due),
            Operation::UpdateLabels { .. } => remote.labels.clone_from(&local.labels),
            Operation::UpdatePriority { .. } => remote.priority = local.priority,
            Operation::UpdateAssignee { .. } => {
                remote.assignee.clone_from(&local.assignee);
                remote.responsible_uid.clone_from(&local.responsible_uid);
            }
            Operation::MoveTask { .. } => {
                remote.project_id.clone_from(&local.project_id);
                remote.parent_id.clone_from(&local.parent_id);
                remote.section_id.clone_from(&local.section_id);
                remote.child_order = local.child_order;
            }
            Operation::MoveTaskParent { .. } => {
                remote.project_id.clone_from(&local.project_id);
                remote.parent_id.clone_from(&local.parent_id);
                remote.section_id.clone_from(&local.section_id);
                remote.child_order = local.child_order;
            }
            Operation::CompleteTask
            | Operation::UncompleteTask
            | Operation::RestoreCompletion { .. } => {
                remote.checked = local.checked;
                if local.checked {
                    remote.child_order = local.child_order;
                }
                if local.due.as_ref().is_some_and(|due| due.is_recurring) {
                    remote.due.clone_from(&local.due);
                }
            }
            Operation::ReorderTasks { .. } => remote.child_order = local.child_order,
            _ => {}
        }
    }
    Ok(())
}

fn task_descends_from(conn: &Connection, id: &str, ancestor: &str) -> Result<bool> {
    Ok(conn.query_row(
        "WITH RECURSIVE ancestors(id) AS (SELECT ?1 UNION SELECT t.parent_id FROM tasks t JOIN ancestors a ON t.id=a.id WHERE t.parent_id IS NOT NULL)
        SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=?2)",
        params![id, ancestor],
        |row| row.get(0),
    )?)
}

fn collaborator_names(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut stmt = conn.prepare("SELECT id,full_name FROM collaborators")?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn collaborators_for_project(
    conn: &Connection,
    project_id: &str,
) -> Result<Vec<RemoteCollaborator>> {
    let mut statement = conn.prepare(
        "SELECT c.id,c.full_name FROM collaborators c WHERE EXISTS (
           SELECT 1 FROM project_collaborators p WHERE p.project_id=?1 AND p.user_id=c.id
         ) OR c.id=(SELECT value FROM meta WHERE key='account_id') ORDER BY lower(c.full_name),c.id",
    )?;
    Ok(statement
        .query_map([project_id], |row| {
            Ok(RemoteCollaborator {
                id: row.get(0)?,
                full_name: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn supersede_rejected_assignments(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.execute("DELETE FROM outbox WHERE entity_id=?1 AND error IS NOT NULL AND json_extract(payload,'$.kind')='update_assignee'", [id])?;
    Ok(())
}

/// Queued operation kinds that move a task, as the outbox payload spells them.
const TASK_MOVE_KINDS: [&str; 2] = ["move_task", "move_task_parent"];

/// The queued operation kinds as a JSON array, so one statement can match any
/// number of them without interpolating values into its SQL.
fn kind_list(kinds: &[&str]) -> Result<String> {
    Ok(serde_json::to_string(kinds)?)
}

/// Whether an operation of one of `kinds` is queued for `id`.
fn has_queued_operation(conn: &Connection, id: &str, kinds: &[&str]) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox WHERE entity_id=?1
         AND json_extract(payload,'$.kind') IN (SELECT value FROM json_each(?2)))",
        params![id, kind_list(kinds)?],
        |row| row.get(0),
    )?)
}

/// Whether an operation of one of `kinds` is queued for `id` after `seq`, which
/// tells a correction queued during a request apart from the request itself.
fn has_queued_operation_after(
    conn: &Connection,
    id: &str,
    seq: i64,
    kinds: &[&str],
) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox WHERE entity_id=?1 AND seq>?2
         AND json_extract(payload,'$.kind') IN (SELECT value FROM json_each(?3)))",
        params![id, seq, kind_list(kinds)?],
        |row| row.get(0),
    )?)
}

/// Whether an operation of one of `kinds` queued for `id` has been permanently
/// rejected, which still leaves it able to overwrite the cached value.
fn has_rejected_operation(conn: &Connection, id: &str, kinds: &[&str]) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox WHERE entity_id=?1 AND error IS NOT NULL
         AND json_extract(payload,'$.kind') IN (SELECT value FROM json_each(?2)))",
        params![id, kind_list(kinds)?],
        |row| row.get(0),
    )?)
}

/// Whether a queued natural-language expression for `id` still mentions a
/// field, which lets Todoist's parser overwrite the cached value even though
/// the local change already matches it.
fn has_pending_expression(
    conn: &Connection,
    id: &str,
    kinds: &[&str],
    mentions: fn(&str) -> bool,
) -> Result<bool> {
    let mut statement = conn.prepare(
        "SELECT payload FROM outbox WHERE entity_id=?1
         AND json_extract(payload,'$.kind') IN (SELECT value FROM json_each(?2))",
    )?;
    let payloads = statement
        .query_map(params![id, kind_list(kinds)?], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(payloads
        .iter()
        .any(|payload| match serde_json::from_str::<Operation>(payload) {
            Ok(
                Operation::QuickEdit { expression, .. } | Operation::QuickAdd { expression, .. },
            ) => mentions(&expression),
            _ => false,
        }))
}

fn has_pending_assignee_edit(conn: &Connection, id: &str) -> Result<bool> {
    has_pending_expression(conn, id, &["quick_edit"], crate::model::contains_assignee)
}

fn has_pending_priority_expression(conn: &Connection, id: &str) -> Result<bool> {
    let kinds = &["quick_edit", "quick_add"];
    has_pending_expression(conn, id, kinds, crate::model::contains_priority)
}

fn resolve_task_id_from(conn: &Connection, id: &str) -> Result<Option<String>> {
    resolve_alias(conn, "task_id_aliases", id)
}

fn resolve_filter_id_from(conn: &Connection, id: &str) -> Result<Option<String>> {
    resolve_alias(conn, "filter_id_aliases", id)
}

fn resolve_project_id_from(conn: &Connection, id: &str) -> Result<Option<String>> {
    resolve_alias(conn, "project_id_aliases", id)
}

fn resolve_alias(conn: &Connection, table: &str, id: &str) -> Result<Option<String>> {
    let mut current = id.to_owned();
    let mut seen = HashSet::new();
    while seen.insert(current.clone()) {
        let next: Option<String> = conn
            .query_row(
                &format!("SELECT new_id FROM {table} WHERE old_id=?1"),
                [&current],
                |row| row.get(0),
            )
            .optional()?;
        match next {
            Some(next) if next != current => current = next,
            _ => break,
        }
    }
    Ok((current != id).then_some(current))
}

fn meta_from(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key=?1", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names.iter().any(|name| name == column))
}

/// Returns true when the column was added by this call.
fn ensure_column(conn: &Connection, table: &str, column: &str, definition: &str) -> Result<bool> {
    if has_column(conn, table, column)? {
        return Ok(false);
    }
    conn.execute_batch(&format!(
        "ALTER TABLE {table} ADD COLUMN {column} {definition}"
    ))?;
    Ok(true)
}

fn copy_legacy_column(
    conn: &Connection,
    table: &str,
    destination: &str,
    source: &str,
) -> Result<()> {
    if has_column(conn, table, source)? {
        conn.execute_batch(&format!(
            "UPDATE {table} SET {destination}={source} WHERE {source} IS NOT NULL"
        ))?;
    }
    Ok(())
}

fn migrate_legacy_spaces(conn: &Connection) -> Result<()> {
    if has_column(conn, "projects", "group_override")? {
        conn.execute(
            "UPDATE projects SET space_override=CASE lower(trim(group_override))
               WHEN 'personal' THEN 1 WHEN 'team' THEN 2 WHEN 'third' THEN 3
               WHEN '0' THEN 0 WHEN '1' THEN 1 WHEN '2' THEN 2 WHEN '3' THEN 3
               WHEN '4' THEN 4 WHEN '5' THEN 5 WHEN '6' THEN 6 WHEN '7' THEN 7
               WHEN '8' THEN 8 WHEN '9' THEN 9 ELSE NULL END
             WHERE group_override IS NOT NULL",
            [],
        )?;
    }
    if has_column(conn, "projects", "team_override")? {
        conn.execute(
            "UPDATE projects SET space_override=CASE CAST(team_override AS INTEGER)
               WHEN 0 THEN 1 WHEN 1 THEN 2 WHEN 2 THEN 3 ELSE NULL END
             WHERE team_override IS NOT NULL AND space_override IS NULL",
            [],
        )?;
    }
    if has_column(conn, "projects", "group_label")? {
        conn.execute(
            "UPDATE projects SET space_override=CASE lower(trim(group_label))
               WHEN 'personal' THEN 1 WHEN 'team' THEN 2 WHEN 'third' THEN 3 ELSE 3 END
             WHERE group_label IS NOT NULL AND trim(group_label)<>'' AND space_override IS NULL",
            [],
        )?;
    }
    Ok(())
}

fn row_to_project(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    let space: Option<u8> = row.get(8)?;
    Ok(Project {
        id: row.get(0)?,
        name: row.get(1)?,
        parent_id: row.get(2)?,
        child_order: row.get(3)?,
        workspace_id: row.get(4)?,
        is_inbox: row.get(5)?,
        is_shared: row.get(6)?,
        can_assign_tasks: row.get(7)?,
        space_override: space.filter(|space| *space < PROJECT_SPACE_COUNT),
        is_hidden: row.get(9)?,
        folder_id: optional_named_column(row, "folder_id")?,
    })
}

fn reconciled_due(conn: &Connection, id: &str, remote: Option<&Due>) -> Result<Option<Due>> {
    let mut due = remote.cloned();
    if let Some(due) = due.as_mut() {
        let old: Option<String> = conn
            .query_row("SELECT due_json FROM tasks WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()?
            .flatten();
        let old = old
            .as_deref()
            .map(serde_json::from_str::<Due>)
            .transpose()?;
        due.preserve_preview_anchor(old.as_ref());
    }
    Ok(due)
}

fn row_to_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
    let labels_json: String = row.get(4)?;
    let due_json: Option<String> = row.get(5)?;
    Ok(Task {
        id: row.get(0)?,
        project_id: row.get(1)?,
        content: row.get(2)?,
        description: row.get(3)?,
        labels: serde_json::from_str(&labels_json).unwrap_or_default(),
        due: due_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok()),
        priority: row.get(6)?,
        child_order: row.get(7)?,
        checked: row.get(8)?,
        parent_id: row.get(9)?,
        assignee: row.get(10)?,
        responsible_uid: optional_named_column(row, "responsible_uid")?,
        section_id: optional_named_column(row, "section_id")?,
    })
}

fn optional_named_column(row: &rusqlite::Row<'_>, name: &str) -> rusqlite::Result<Option<String>> {
    match row.get(name) {
        Err(rusqlite::Error::InvalidColumnName(_)) => Ok(None),
        result => result,
    }
}

fn append_deleted_task_tree(id: &str, remaining: &mut HashMap<String, Task>, tree: &mut Vec<Task>) {
    let Some(task) = remaining.remove(id) else {
        return;
    };
    tree.push(task);
    let child_ids = remaining
        .values()
        .filter(|candidate| candidate.parent_id.as_deref() == Some(id))
        .map(|candidate| candidate.id.clone())
        .collect::<Vec<_>>();
    for child_id in child_ids {
        append_deleted_task_tree(&child_id, remaining, tree);
    }
}

fn row_to_outbox(row: &rusqlite::Row<'_>) -> rusqlite::Result<OutboxEntry> {
    let payload: String = row.get(3)?;
    let operation = serde_json::from_str(&payload).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            payload.len(),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })?;
    Ok(OutboxEntry {
        seq: row.get(0)?,
        uuid: row.get(1)?,
        entity_id: row.get(2)?,
        operation,
        checkpoint: serde_json::from_str(&row.get::<_, String>(4)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                4,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
    })
}

fn pending_entity_ids(
    conn: &Connection,
) -> Result<(HashSet<String>, HashSet<String>, HashSet<String>)> {
    pending_entity_ids_after(conn, 0)
}

fn pending_entity_ids_after(
    conn: &Connection,
    seq: i64,
) -> Result<(HashSet<String>, HashSet<String>, HashSet<String>)> {
    let mut tasks = HashSet::new();
    let mut filters = HashSet::new();
    let mut projects = HashSet::new();
    let mut stmt = conn.prepare("SELECT entity_id,payload FROM outbox WHERE seq>?1")?;
    let rows = stmt.query_map([seq], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, payload) = row?;
        match serde_json::from_str::<Operation>(&payload)? {
            Operation::AddFilter { .. } | Operation::UpdateFilter { .. } => {
                filters.insert(id);
            }
            Operation::AddProject { .. } | Operation::UpdateProject { .. } => {
                projects.insert(id);
            }
            Operation::ReorderProjects { .. }
            | Operation::ReorderTasks { .. }
            | Operation::OrderResources { .. } => {}
            _ => {
                tasks.insert(id);
            }
        }
    }
    // Parent operations also mutate their descendants on the server. Protect
    // the whole affected tree while the corresponding command is pending.
    let mut affected = tasks.clone();
    loop {
        let mut stmt =
            conn.prepare("SELECT id,parent_id FROM tasks WHERE parent_id IS NOT NULL")?;
        let mut changed = false;
        for row in stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (id, parent) = row?;
            if affected.contains(&parent) {
                changed |= affected.insert(id);
            }
        }
        if !changed {
            break;
        }
    }
    tasks.extend(affected);
    Ok((tasks, filters, projects))
}

fn queue(tx: &Transaction<'_>, entity_id: &str, operation: Operation) -> Result<()> {
    tx.execute(
        "INSERT INTO outbox(uuid,entity_id,payload) VALUES(?1,?2,?3)",
        params![
            Uuid::new_v4().to_string(),
            entity_id,
            serde_json::to_string(&operation)?
        ],
    )?;
    Ok(())
}

fn remove_pending_priority_updates(tx: &Transaction<'_>, entity_id: &str) -> Result<()> {
    // Priority is an absolute field write, so the newest explicit choice
    // replaces unsent or confirmed rejected earlier attempts. A claimed
    // operation may already have reached Todoist and is left for the newer
    // value to follow instead.
    tx.execute(
        "DELETE FROM outbox WHERE entity_id=?1 AND (claimed=0 OR error IS NOT NULL)
         AND json_extract(payload,'$.kind')='update_priority'",
        [entity_id],
    )?;
    Ok(())
}

fn supersede_rejected_task_moves(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let rejected = tx
        .prepare(
            "SELECT seq FROM outbox WHERE entity_id=?1 AND error IS NOT NULL
             AND json_extract(payload,'$.kind') IN (SELECT value FROM json_each(?2))
             ORDER BY seq",
        )?
        .query_map(params![id, kind_list(&TASK_MOVE_KINDS)?], |row| {
            row.get::<_, i64>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for seq in rejected {
        let placement: Option<(i64, String, String, bool)> = tx
            .query_row("SELECT seq,entity_id,payload,claimed FROM outbox WHERE seq>?1 ORDER BY seq LIMIT 1", [seq], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .optional()?;
        if let Some((next_seq, entity, payload, false)) = placement
            && entity == id
            && matches!(serde_json::from_str::<Operation>(&payload)?,Operation::OrderResources{plans} if plans.len()==1 && !plans[0].full && plans[0].positions.len()==1 && plans[0].positions[0].id==id)
        {
            tx.execute("DELETE FROM outbox WHERE seq=?1", [next_seq])?;
        }
        tx.execute("DELETE FROM outbox WHERE seq=?1", [seq])?;
    }
    Ok(())
}

fn supersede_rejected_task_updates(tx: &Transaction<'_>, id: &str, deleting: bool) -> Result<()> {
    let entries = tx
        .prepare(
            "SELECT seq,payload,checkpoint FROM outbox WHERE entity_id=?1 AND error IS NOT NULL",
        )?
        .query_map([id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (seq, payload, checkpoint) in entries {
        let operation: Operation = serde_json::from_str(&payload)?;
        if matches!(operation, Operation::QuickAdd { .. }) {
            continue;
        }
        if !deleting
            && !matches!(
                operation,
                Operation::QuickEdit { .. }
                    | Operation::UpdateTask { .. }
                    | Operation::RenameTask { .. }
            )
        {
            continue;
        }
        if matches!(operation, Operation::QuickEdit { .. }) {
            let checkpoint: serde_json::Value = serde_json::from_str(&checkpoint)?;
            if checkpoint["cleanup"] != true
                && checkpoint["cleanup_queued"] != true
                && let Some(parser_id) = checkpoint
                    .pointer("/parsed/id")
                    .and_then(serde_json::Value::as_str)
            {
                queue(tx, parser_id, Operation::DeleteTask)?;
            }
        }
        tx.execute("DELETE FROM outbox WHERE seq=?1", [seq])?;
    }
    Ok(())
}

fn queue_filter_change(
    tx: &Transaction<'_>,
    entity_id: &str,
    name: &str,
    query: &str,
    is_favorite: bool,
    is_workspace: bool,
) -> Result<()> {
    let entries = {
        let mut stmt = tx.prepare("SELECT seq,payload FROM outbox WHERE entity_id=?1 AND (claimed=0 OR error IS NOT NULL) ORDER BY seq")?;
        stmt.query_map([entity_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut pending_add = None;
    let mut stale_updates = Vec::new();
    for (seq, payload) in entries {
        match serde_json::from_str::<Operation>(&payload) {
            Ok(Operation::AddFilter { .. }) => pending_add = Some(seq),
            Ok(Operation::UpdateFilter { .. }) => stale_updates.push(seq),
            _ => {}
        }
    }
    for seq in stale_updates {
        tx.execute("DELETE FROM outbox WHERE seq=?1", [seq])?;
    }
    if let Some(seq) = pending_add {
        tx.execute(
            "UPDATE outbox SET payload=?2,uuid=?3,claimed=0,error=NULL,checkpoint='null' WHERE seq=?1",
            params![
                seq,
                serde_json::to_string(&Operation::AddFilter {
                    name: name.to_owned(),
                    query: query.to_owned(),
                    is_favorite,
                })?,
                Uuid::new_v4().to_string()
            ],
        )?;
    } else {
        queue(
            tx,
            entity_id,
            Operation::UpdateFilter {
                name: name.to_owned(),
                query: query.to_owned(),
                is_favorite,
                is_workspace,
            },
        )?;
    }
    Ok(())
}

fn queue_project_rename(tx: &Transaction<'_>, entity_id: &str, name: &str) -> Result<()> {
    let entries = {
        let mut stmt = tx.prepare("SELECT seq,payload FROM outbox WHERE entity_id=?1 AND (claimed=0 OR error IS NOT NULL) ORDER BY seq")?;
        stmt.query_map([entity_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut pending_add = None;
    let mut stale_updates = Vec::new();
    for (seq, payload) in entries {
        match serde_json::from_str::<Operation>(&payload) {
            Ok(Operation::AddProject { .. }) => pending_add = Some(seq),
            Ok(Operation::UpdateProject { .. }) => stale_updates.push(seq),
            _ => {}
        }
    }
    for seq in stale_updates {
        tx.execute("DELETE FROM outbox WHERE seq=?1", [seq])?;
    }
    if let Some(seq) = pending_add {
        tx.execute(
            "UPDATE outbox SET payload=?2,uuid=?3,claimed=0,error=NULL,checkpoint='null' WHERE seq=?1",
            params![seq, serde_json::to_string(&Operation::AddProject { name: name.to_owned() })?, Uuid::new_v4().to_string()],
        )?;
    } else {
        queue(
            tx,
            entity_id,
            Operation::UpdateProject {
                name: name.to_owned(),
            },
        )?;
    }
    Ok(())
}

fn rewrite_task_references(tx: &Transaction<'_>, old_id: &str, new_id: &str) -> Result<()> {
    let entries = {
        let mut stmt = tx.prepare("SELECT seq,payload FROM outbox ORDER BY seq")?;
        stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (seq, payload) in entries {
        let Ok(mut operation) = serde_json::from_str::<Operation>(&payload) else {
            continue;
        };
        let changed = match &mut operation {
            Operation::QuickAdd { parent_id, .. } | Operation::MoveTaskParent { parent_id, .. }
                if parent_id.as_deref() == Some(old_id) =>
            {
                *parent_id = Some(new_id.to_owned());
                true
            }
            Operation::ReorderTasks { tasks } => {
                let mut changed = false;
                for task in tasks {
                    if task.id == old_id {
                        task.id = new_id.to_owned();
                        changed = true;
                    }
                }
                changed
            }
            Operation::OrderResources { plans } => {
                let mut changed = false;
                for plan in plans {
                    if let OrderScope::Tasks { parent_id, .. } = &mut plan.scope {
                        for position in &mut plan.positions {
                            if position.id == old_id {
                                position.id = new_id.to_owned();
                                changed = true;
                            }
                        }
                        if parent_id.as_deref() == Some(old_id) {
                            *parent_id = Some(new_id.to_owned());
                            changed = true;
                        }
                    }
                }
                changed
            }
            _ => false,
        };
        if changed {
            tx.execute(
                "UPDATE outbox SET payload=?2 WHERE seq=?1",
                params![seq, serde_json::to_string(&operation)?],
            )?;
        }
    }
    Ok(())
}

fn remap_task_id(tx: &Transaction<'_>, old_id: &str, new_id: &str) -> Result<()> {
    if old_id == new_id {
        return Ok(());
    }
    tx.execute(
        "UPDATE OR REPLACE tasks SET id=?2 WHERE id=?1",
        params![old_id, new_id],
    )?;
    tx.execute(
        "UPDATE outbox SET entity_id=?2 WHERE entity_id=?1",
        params![old_id, new_id],
    )?;
    rewrite_task_references(tx, old_id, new_id)?;
    order_storage::remap(tx, old_id, new_id, false)?;
    tx.execute(
        "UPDATE tasks SET parent_id=?2 WHERE parent_id=?1",
        params![old_id, new_id],
    )?;
    tx.execute(
        "UPDATE OR IGNORE filter_tasks SET task_id=?2 WHERE task_id=?1",
        params![old_id, new_id],
    )?;
    tx.execute("DELETE FROM filter_tasks WHERE task_id=?1", [old_id])?;
    let restored_alias: Option<String> = tx
        .query_row(
            "SELECT new_id FROM task_id_aliases WHERE old_id=?1 AND rewrite_pending=0",
            [old_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(restored) = restored_alias {
        tx.execute(
            "INSERT OR REPLACE INTO task_id_aliases(old_id,new_id,rewrite_pending) VALUES(?1,?2,0)",
            params![new_id, restored],
        )?;
    } else {
        tx.execute(
            "INSERT INTO task_id_aliases(old_id,new_id) VALUES(?1,?2) ON CONFLICT(old_id) DO UPDATE SET new_id=excluded.new_id",
            params![old_id, new_id],
        )?;
    }
    Ok(())
}

fn view_preference_key(nav: &NavId) -> (&str, &str) {
    match nav {
        NavId::Project(id) => ("project", id),
        NavId::Filter(id) => ("filter", id),
        NavId::Today => ("view", "today"),
        NavId::Upcoming => ("view", "upcoming"),
    }
}

fn view_preference_nav(kind: &str, id: &str) -> Result<NavId> {
    Ok(match (kind, id) {
        ("project", _) => NavId::Project(id.into()),
        ("filter", _) => NavId::Filter(id.into()),
        ("view", "today") => NavId::Today,
        ("view", "upcoming") => NavId::Upcoming,
        _ => bail!("Unrecognized saved task view preference: {kind}/{id}"),
    })
}

fn remap_view_preference(
    tx: &Transaction<'_>,
    kind: &str,
    old_id: &str,
    new_id: &str,
) -> Result<()> {
    if old_id == new_id {
        return Ok(());
    }
    tx.execute("INSERT INTO view_preferences(kind,id,show_completed,sort_alphabetically) SELECT kind,?3,show_completed,sort_alphabetically FROM view_preferences WHERE kind=?1 AND id=?2 ON CONFLICT(kind,id) DO NOTHING",params![kind,old_id,new_id])?;
    tx.execute(
        "DELETE FROM view_preferences WHERE kind=?1 AND id=?2",
        params![kind, old_id],
    )?;
    Ok(())
}

fn rewrite_project_references(tx: &Transaction<'_>, old_id: &str, new_id: &str) -> Result<()> {
    remap_view_preference(tx, "project", old_id, new_id)?;
    if old_id != new_id {
        tx.execute(
            "INSERT OR IGNORE INTO project_collaborators(project_id,user_id) SELECT ?2,user_id FROM project_collaborators WHERE project_id=?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "DELETE FROM project_collaborators WHERE project_id=?1",
            [old_id],
        )?;
    }
    let entries = tx
        .prepare("SELECT seq,payload FROM outbox ORDER BY seq")?
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (seq, payload) in entries {
        let mut operation: Operation = serde_json::from_str(&payload)?;
        match &mut operation {
            Operation::QuickAdd { project_id, .. }
            | Operation::MoveTask { project_id }
            | Operation::MoveTaskParent { project_id, .. }
                if project_id == old_id =>
            {
                *project_id = new_id.to_owned()
            }
            Operation::ReorderProjects { projects } => {
                for project in projects {
                    if project.id == old_id {
                        project.id = new_id.to_owned();
                    }
                }
            }
            Operation::OrderResources { plans } => {
                for plan in plans {
                    match &mut plan.scope {
                        OrderScope::Tasks { project_id, .. }
                        | OrderScope::Sections { project_id }
                            if project_id == old_id =>
                        {
                            *project_id = new_id.to_owned()
                        }
                        OrderScope::Projects { parent_id, .. }
                            if parent_id.as_deref() == Some(old_id) =>
                        {
                            *parent_id = Some(new_id.to_owned())
                        }
                        _ => {}
                    }
                    if matches!(plan.scope, OrderScope::Projects { .. }) {
                        for position in &mut plan.positions {
                            if position.id == old_id {
                                position.id = new_id.to_owned();
                            }
                        }
                    }
                }
            }
            _ => continue,
        }
        tx.execute(
            "UPDATE outbox SET payload=?2 WHERE seq=?1",
            params![seq, serde_json::to_string(&operation)?],
        )?;
    }
    Ok(())
}

fn repair_outbox_task_aliases(conn: &Connection) -> Result<()> {
    let aliases = {
        let mut stmt =
            conn.prepare("SELECT old_id,new_id FROM task_id_aliases WHERE rewrite_pending=1")?;
        stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if aliases.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    for (old_id, new_id) in aliases {
        tx.execute(
            "UPDATE outbox SET entity_id=?2 WHERE entity_id=?1",
            params![old_id, new_id],
        )?;
        rewrite_task_references(&tx, &old_id, &new_id)?;
    }
    tx.commit()?;
    Ok(())
}

fn remove_pending_due_updates(conn: &Connection, entity_id: &str) -> Result<()> {
    let sequences = {
        let mut stmt = conn.prepare("SELECT seq,payload FROM outbox WHERE entity_id=?1 AND (claimed=0 OR error IS NOT NULL)")?;
        let rows = stmt.query_map([entity_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut sequences = Vec::new();
        for row in rows {
            let (seq, payload) = row?;
            if matches!(
                serde_json::from_str::<Operation>(&payload),
                Ok(Operation::UpdateDue { .. } | Operation::RestoreDue { .. })
            ) {
                sequences.push(seq);
            }
        }
        sequences
    };
    for seq in sequences {
        conn.execute("DELETE FROM outbox WHERE seq=?1", [seq])?;
    }
    Ok(())
}

fn compact_pending_due_updates(conn: &Connection) -> Result<()> {
    let stale_sequences = {
        let mut stmt =
            conn.prepare("SELECT seq,entity_id,payload FROM outbox WHERE claimed=0 ORDER BY seq")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut latest_by_entity = HashMap::<String, i64>::new();
        let mut stale = Vec::new();
        for row in rows {
            let (seq, entity_id, payload) = row?;
            if matches!(
                serde_json::from_str::<Operation>(&payload),
                Ok(Operation::UpdateDue { .. })
            ) && let Some(previous) = latest_by_entity.insert(entity_id, seq)
            {
                stale.push(previous);
            }
        }
        stale
    };
    if stale_sequences.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    for seq in stale_sequences {
        tx.execute("DELETE FROM outbox WHERE seq=?1", [seq])?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn store() -> Store {
        let dir = tempdir().unwrap().keep();
        Store::open(dir.join("test.db")).unwrap()
    }

    fn assignment_store() -> Store {
        let store = store();
        store
            .merge_remote(
                &serde_json::from_value::<Vec<RemoteProject>>(serde_json::json!([
                    {"id":"team","name":"Team","workspace_id":"workspace","can_assign_tasks":true}
                ]))
                .unwrap(),
                &serde_json::from_value::<Vec<RemoteTask>>(serde_json::json!([
                    {"id":"task","project_id":"team","content":"Task"}
                ]))
                .unwrap(),
                &[],
                &[],
            )
            .unwrap();
        store
            .merge_collaborators(
                &serde_json::from_value::<Vec<RemoteCollaborator>>(serde_json::json!([
                    {"id":"ada","full_name":"Ada Lovelace"}, {"id":"bob","full_name":"Bob Example"}
                ]))
                .unwrap(),
            )
            .unwrap();
        store
            .merge_collaborator_states(
                &serde_json::from_value::<Vec<RemoteCollaboratorState>>(serde_json::json!([
                    {"project_id":"team","user_id":"ada","state":"active"},
                    {"project_id":"team","user_id":"bob","state":"active"}
                ]))
                .unwrap(),
                true,
            )
            .unwrap();
        store
    }

    #[test]
    fn collaborator_membership_migrates_and_handles_incremental_departures_and_full_snapshots() {
        let store = assignment_store();
        store.set_sync_token("before-upgrade").unwrap();
        store
            .connect()
            .unwrap()
            .execute_batch("DROP TABLE project_collaborators; PRAGMA user_version=12;")
            .unwrap();
        let migrated = Store::open(store.path.clone()).unwrap();
        assert_eq!(migrated.sync_token().unwrap(), "*");
        assert!(migrated.project_collaborators("team").unwrap().is_empty());
        assert_eq!(migrated.task("task").unwrap().unwrap().content, "Task");
        migrated
            .merge_collaborator_states(
                &serde_json::from_value::<Vec<RemoteCollaboratorState>>(serde_json::json!([
                    {"project_id":"team","user_id":"ada","state":"active"},
                    {"project_id":"team","user_id":"bob","state":"active"}
                ]))
                .unwrap(),
                true,
            )
            .unwrap();
        migrated
            .merge_collaborator_states(
                &serde_json::from_value::<Vec<RemoteCollaboratorState>>(serde_json::json!([
                    {"project_id":"team","user_id":"ada","is_deleted":true}
                ]))
                .unwrap(),
                false,
            )
            .unwrap();
        assert_eq!(migrated.project_collaborators("team").unwrap()[0].id, "bob");
        migrated.set_sync_token("incremental").unwrap();
        let reopened = Store::open(store.path.clone()).unwrap();
        assert_eq!(reopened.sync_token().unwrap(), "incremental");
        assert_eq!(reopened.project_collaborators("team").unwrap()[0].id, "bob");
        reopened.merge_collaborator_states(&[], true).unwrap();
        assert!(reopened.project_collaborators("team").unwrap().is_empty());
    }

    #[test]
    fn literal_title_batches_are_atomic_validate_all_targets_and_preserve_other_fields() {
        let store = assignment_store();
        store.update_assignee("task", Some("ada")).unwrap();
        for entry in store.outbox().unwrap() {
            store.finish_outbox(entry.seq).unwrap();
        }
        let second: RemoteTask = serde_json::from_value(serde_json::json!({"id":"second","project_id":"team","content":"Second","description":"Keep note","checked":true,"priority":3})).unwrap();
        store.merge_remote(&[], &[second], &[], &[]).unwrap();
        let before = store.task("task").unwrap().unwrap();
        for invalid in [
            TaskTitle {
                id: "missing".into(),
                content: "Missing task".into(),
            },
            TaskTitle {
                id: "second".into(),
                content: "  ".into(),
            },
            TaskTitle {
                id: "task".into(),
                content: "Duplicate target".into(),
            },
            TaskTitle {
                id: "second".into(),
                content: "Embedded\nline break".into(),
            },
        ] {
            assert!(
                store
                    .rename_tasks(&[
                        TaskTitle {
                            id: "task".into(),
                            content: "Must roll back".into()
                        },
                        invalid
                    ])
                    .is_err()
            );
            assert_eq!(store.task("task").unwrap().unwrap(), before);
            assert_eq!(store.outbox_len().unwrap(), 0);
        }
        let titles = [
            TaskTitle {
                id: "task".into(),
                content: "  tomorrow @literal p1 +Name  ".into(),
            },
            TaskTitle {
                id: "second".into(),
                content: "Same title".into(),
            },
        ];
        let (old, new) = store.rename_tasks(&titles).unwrap();
        assert_eq!(old.len(), 2);
        assert_eq!(new, titles);
        let mut expected = before;
        expected.content = titles[0].content.clone();
        assert_eq!(store.task("task").unwrap().unwrap(), expected);
        let second = store.task("second").unwrap().unwrap();
        assert!(second.checked);
        assert_eq!(second.priority, 3);
        assert_eq!(second.description, "Keep note");
        assert_eq!(store.outbox_len().unwrap(), 2);
        assert!(store.rename_tasks(&titles).unwrap().1.is_empty());
        assert_eq!(store.outbox_len().unwrap(), 2);
    }

    #[test]
    fn title_renames_protect_creation_and_edit_writebacks_without_freezing_other_fields() {
        let store = assignment_store();
        store
            .edit_task("task", "Parsed tomorrow", "Old note")
            .unwrap();
        let edit = store.claim_next_outbox().unwrap().unwrap();
        store
            .rename_tasks(&[TaskTitle {
                id: "task".into(),
                content: "Literal tomorrow p1".into(),
            }])
            .unwrap();
        let mut parsed = store.task("task").unwrap().unwrap();
        parsed.content = "Parsed".into();
        parsed.description = "Parsed note".into();
        parsed.priority = 4;
        store.apply_synced_task_edit(&parsed, edit.seq).unwrap();
        let task = store.task("task").unwrap().unwrap();
        assert_eq!(task.content, "Literal tomorrow p1");
        assert_eq!(task.description, "Parsed note");
        assert_eq!(task.priority, 4);
        let local = store
            .add_task(
                "Unparsed tomorrow",
                &store.project("team").unwrap().unwrap(),
            )
            .unwrap();
        let (before, _) = store
            .rename_tasks(&[TaskTitle {
                id: local.clone(),
                content: "Literal created title".into(),
            }])
            .unwrap();
        let created: RemoteTask =
            serde_json::from_value(serde_json::json!({"id":"created","project_id":"team","content":"Unparsed","description":"Creation response note","responsible_uid":"ada","priority":3})).unwrap();
        store.replace_task_id(&local, &created).unwrap();
        let task = store.task(&local).unwrap().unwrap();
        assert_eq!(task.content, "Literal created title");
        assert_eq!(task.description, "Creation response note");
        assert_eq!(task.responsible_uid.as_deref(), Some("ada"));
        store.rename_tasks(&before).unwrap();
        let restored = store.task("created").unwrap().unwrap();
        assert_eq!(restored.content, "Unparsed tomorrow");
        assert_eq!(restored.description, "Creation response note");
        assert_eq!(restored.priority, 3);
    }

    #[test]
    fn assignments_are_atomic_and_pending_ids_survive_parsing_creation_and_history() {
        let store = assignment_store();
        let before = store.task("task").unwrap().unwrap();
        assert!(store.update_assignee("task", Some("outsider")).is_err());
        assert_eq!(store.task("task").unwrap().unwrap(), before);
        assert_eq!(store.outbox_len().unwrap(), 0);
        store
            .edit_task("task", "Edited +Bob", "Description")
            .unwrap();
        let edit = store.claim_next_outbox().unwrap().unwrap();
        store.update_assignee("task", Some("ada")).unwrap();
        let mut parsed = before.clone();
        parsed.content = "Edited".into();
        parsed.responsible_uid = Some("bob".into());
        parsed.assignee = Some("Bob Example".into());
        store.apply_synced_task_edit(&parsed, edit.seq).unwrap();
        let current = store.task("task").unwrap().unwrap();
        assert_eq!(current.responsible_uid.as_deref(), Some("ada"));
        assert_eq!(current.assignee.as_deref(), Some("Ada Lovelace"));
        store.apply_task_snapshot(&before).unwrap();
        assert!(
            store
                .task("task")
                .unwrap()
                .unwrap()
                .responsible_uid
                .is_none()
        );

        let project = store.project("team").unwrap().unwrap();
        let local_id = store.add_task("Pending", &project).unwrap();
        store.update_assignee(&local_id, Some("ada")).unwrap();
        let remote: RemoteTask = serde_json::from_value(
            serde_json::json!({"id":"created","project_id":"team","content":"Pending"}),
        )
        .unwrap();
        store.replace_task_id(&local_id, &remote).unwrap();
        let mapped = store.task(&local_id).unwrap().unwrap();
        assert_eq!(mapped.responsible_uid.as_deref(), Some("ada"));
        assert_eq!(mapped.assignee.as_deref(), Some("Ada Lovelace"));
        let mut unassigned = mapped.clone();
        unassigned.responsible_uid = None;
        unassigned.assignee = None;
        store.apply_task_snapshot(&unassigned).unwrap();
        store.apply_task_snapshot(&mapped).unwrap();
        assert_eq!(
            store
                .task("created")
                .unwrap()
                .unwrap()
                .responsible_uid
                .as_deref(),
            Some("ada")
        );
    }

    fn queued_priorities(store: &Store) -> Vec<u8> {
        store
            .outbox()
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry.operation {
                Operation::UpdatePriority { priority } => Some(priority),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn priority_changes_apply_locally_and_replace_unsent_or_rejected_attempts() {
        let store = store();
        store
            .merge_remote(&[], &[remote_task("task", None)], &[], &[])
            .unwrap();

        assert!(store.update_priority("task", 4).unwrap());
        assert_eq!(store.task("task").unwrap().unwrap().priority, 4);
        assert_eq!(queued_priorities(&store), vec![4]);

        // An unchanged priority is reported without queueing redundant work.
        assert!(!store.update_priority("task", 4).unwrap());
        assert_eq!(queued_priorities(&store), vec![4]);

        // A newer choice replaces an attempt that has not been sent yet.
        assert!(store.update_priority("task", 2).unwrap());
        assert_eq!(store.task("task").unwrap().unwrap().priority, 2);
        assert_eq!(queued_priorities(&store), vec![2]);

        // A claimed request may already have reached Todoist, so the newer
        // value follows it rather than rewriting it.
        let claimed = store.claim_next_outbox().unwrap().unwrap();
        assert!(store.update_priority("task", 1).unwrap());
        assert_eq!(queued_priorities(&store), vec![2, 1]);

        // The confirmed rejection is superseded by that newer value, so the
        // task stops being blocked without the user repeating the change.
        store.fail_outbox(claimed.seq, "rejected").unwrap();
        assert_eq!(queued_priorities(&store), vec![1]);
        assert!(store.outbox_error().unwrap().is_none());
        assert!(store.claim_next_outbox().unwrap().is_some());

        assert!(store.update_priority("task", 5).is_err());
        assert!(store.update_priority("task", 0).is_err());
        assert!(store.update_priority("missing", 3).is_err());
    }

    #[test]
    fn repeating_a_priority_queues_it_again_while_an_expression_could_still_change_it() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let task = store.add_task("Write report p1", &inbox).unwrap();

        // Todoist has not parsed the expression yet, so an explicit p4 must be
        // recorded even though the cached task still shows the default.
        assert_eq!(store.task(&task).unwrap().unwrap().priority, 1);
        assert!(store.update_priority(&task, 1).unwrap());
        assert_eq!(queued_priorities(&store), vec![1]);

        // Without such a pending expression the same value is a no-op again.
        let plain = store.add_task("Write summary", &inbox).unwrap();
        assert!(!store.update_priority(&plain, 1).unwrap());
        assert!(queued_priorities(&store).len() == 1);
    }

    #[test]
    fn a_rejected_priority_change_survives_until_it_is_corrected() {
        let store = store();
        store
            .merge_remote(&[], &[remote_task("task", None)], &[], &[])
            .unwrap();
        store.update_priority("task", 4).unwrap();
        let claimed = store.claim_next_outbox().unwrap().unwrap();
        store.fail_outbox(claimed.seq, "rejected priority").unwrap();

        // Nothing newer exists, so the rejection stays durable and visible.
        assert_eq!(queued_priorities(&store), vec![4]);
        assert_eq!(
            store.outbox_error().unwrap().as_deref(),
            Some("rejected priority")
        );

        // Choosing a priority again supersedes it, even the rejected value.
        assert!(store.update_priority("task", 4).unwrap());
        assert_eq!(queued_priorities(&store), vec![4]);
        assert!(store.outbox_error().unwrap().is_none());
    }

    #[test]
    fn undo_before_an_assignee_edit_upload_queues_a_compensating_assignment() {
        let store = assignment_store();
        let before = store.task("task").unwrap().unwrap();
        store.edit_task("task", "Task +Ada", "").unwrap();
        store.apply_task_snapshot(&before).unwrap();
        assert!(store.outbox().unwrap().iter().any(|entry| matches!(
            entry.operation,
            Operation::UpdateAssignee {
                responsible_uid: None
            }
        )));
    }

    #[test]
    fn restoring_an_assignment_snapshot_moves_to_the_project_before_assigning() {
        let store = assignment_store();
        store
            .merge_remote(
                &serde_json::from_value::<Vec<RemoteProject>>(serde_json::json!([
                    {"id":"other","name":"Other Team Project","workspace_id":"workspace"}
                ]))
                .unwrap(),
                &[],
                &[],
                &[],
            )
            .unwrap();
        store
            .merge_collaborator_states(
                &serde_json::from_value::<Vec<RemoteCollaboratorState>>(serde_json::json!([
                    {"project_id":"other","user_id":"ada","state":"active"}
                ]))
                .unwrap(),
                false,
            )
            .unwrap();
        let mut snapshot = store.task("task").unwrap().unwrap();
        snapshot.project_id = "other".into();
        snapshot.responsible_uid = Some("ada".into());
        snapshot.assignee = Some("Ada Lovelace".into());
        store.apply_task_snapshot(&snapshot).unwrap();
        let queued = store.outbox().unwrap();
        let moved = queued
            .iter()
            .position(|entry| matches!(entry.operation, Operation::MoveTask { .. }))
            .unwrap();
        let assigned = queued
            .iter()
            .position(|entry| matches!(entry.operation, Operation::UpdateAssignee { .. }))
            .unwrap();
        assert!(moved < assigned);
    }

    #[test]
    fn correcting_an_inflight_or_rejected_assignee_preserves_other_edits_and_failures() {
        let store = assignment_store();
        store.update_assignee("task", Some("ada")).unwrap();
        let claimed = store.claim_next_outbox().unwrap().unwrap();
        store.update_assignee("task", Some("bob")).unwrap();
        assert_eq!(store.outbox().unwrap()[0].uuid, claimed.uuid);
        assert!(matches!(&store.outbox().unwrap()[0].operation,
            Operation::UpdateAssignee { responsible_uid: Some(uid) } if uid=="ada"));
        store
            .fail_outbox(claimed.seq, "Collaborator left the project")
            .unwrap();
        let correction = store.claim_next_outbox().unwrap().unwrap();
        assert!(matches!(&correction.operation,
            Operation::UpdateAssignee { responsible_uid: Some(uid) } if uid=="bob"));
        store
            .fail_outbox(correction.seq, "Assignment rejected")
            .unwrap();
        store.update_due("task", "invalid date").unwrap();
        let due = store
            .outbox()
            .unwrap()
            .into_iter()
            .find(|entry| matches!(entry.operation, Operation::UpdateDue { .. }))
            .unwrap();
        store.fail_outbox(due.seq, "Invalid date").unwrap();
        store.update_assignee("task", None).unwrap();
        assert!(
            store
                .outbox()
                .unwrap()
                .iter()
                .any(|entry| entry.seq == due.seq)
        );
        assert!(
            !store
                .outbox()
                .unwrap()
                .iter()
                .any(|entry| entry.seq == correction.seq)
        );
        assert!(
            store
                .task("task")
                .unwrap()
                .unwrap()
                .responsible_uid
                .is_none()
        );
    }

    fn remote_filter(id: &str, name: &str, query: &str, favorite: bool) -> RemoteFilter {
        RemoteFilter {
            id: id.into(),
            name: name.into(),
            query: query.into(),
            workspace_id: None,
            item_order: 0,
            is_favorite: favorite,
            is_frozen: false,
            is_deleted: false,
        }
    }

    #[test]
    fn scoped_completed_visibility_migrates_without_spreading_the_old_global_flag() {
        let store = store();
        let mut history = remote_task("history", None);
        history.checked = true;
        store.merge_remote(&[], &[history], &[], &[]).unwrap();
        let inbox = store.project("inbox").unwrap().unwrap();
        store.add_task("Pending draft", &inbox).unwrap();
        store
            .set_task_view_preferences(TaskViewPreferences {
                group_by_label: false,
            })
            .unwrap();
        store.set_meta("task_view_show_completed", "true").unwrap();
        store
            .set_meta("task_view_sort_alphabetically", "true")
            .unwrap();
        store.set_sync_token("keep-token").unwrap();
        let before = store
            .outbox()
            .unwrap()
            .into_iter()
            .map(|entry| (entry.uuid, serde_json::to_string(&entry.operation).unwrap()))
            .collect::<Vec<_>>();
        let conn = store.connect().unwrap();
        conn.execute_batch("DROP TABLE view_preferences; PRAGMA user_version=10;")
            .unwrap();
        drop(conn);
        let reopened = Store::open(store.path.clone()).unwrap();
        assert!(reopened.completed_task_visibility().unwrap().is_empty());
        assert!(reopened.alphabetical_sort_preferences().unwrap().is_empty());
        assert!(reopened.meta("task_view_show_completed").unwrap().is_none());
        assert!(
            reopened
                .meta("task_view_sort_alphabetically")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            reopened.task_view_preferences().unwrap(),
            TaskViewPreferences {
                group_by_label: false
            }
        );
        assert_eq!(reopened.sync_token().unwrap(), "*");
        assert!(
            reopened
                .tasks_for_view(&NavId::Project("inbox".into()), true)
                .unwrap()
                .iter()
                .any(|task| task.id == "history" && task.checked)
        );
        assert_eq!(
            reopened
                .outbox()
                .unwrap()
                .into_iter()
                .map(|entry| (entry.uuid, serde_json::to_string(&entry.operation).unwrap()))
                .collect::<Vec<_>>(),
            before
        );
        let version: i64 = reopened
            .connect()
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 13);
    }

    #[test]
    fn alphabetical_sort_is_namespaced_and_follows_project_and_filter_aliases() {
        let store = store();
        for (nav, value) in [
            (NavId::Project("today".into()), true),
            (NavId::Filter("today".into()), false),
            (NavId::Today, true),
            (NavId::Upcoming, false),
        ] {
            store.set_alphabetical_sort(&nav, value).unwrap();
        }
        let choices = store.alphabetical_sort_preferences().unwrap();
        assert_eq!(choices.len(), 4);
        assert_eq!(choices.get(&NavId::Project("today".into())), Some(&true));
        assert_eq!(choices.get(&NavId::Filter("today".into())), Some(&false));
        assert_eq!(choices.get(&NavId::Today), Some(&true));
        assert_eq!(choices.get(&NavId::Upcoming), Some(&false));
        let project = store.add_project("Work").unwrap();
        let filter = store.add_filter("Work", "all", true).unwrap();
        let queued = store.outbox_len().unwrap();
        store
            .set_alphabetical_sort(&NavId::Project(project.clone()), true)
            .unwrap();
        store
            .set_alphabetical_sort(&NavId::Filter(filter.clone()), true)
            .unwrap();
        store
            .replace_project_id(&project, "project-server")
            .unwrap();
        store.replace_filter_id(&filter, "filter-server").unwrap();
        let choices = store.alphabetical_sort_preferences().unwrap();
        assert_eq!(
            choices.get(&NavId::Project("project-server".into())),
            Some(&true)
        );
        assert_eq!(
            choices.get(&NavId::Filter("filter-server".into())),
            Some(&true)
        );
        assert!(!choices.contains_key(&NavId::Project(project.clone())));
        assert!(!choices.contains_key(&NavId::Filter(filter.clone())));
        store
            .set_alphabetical_sort(&NavId::Project(project), false)
            .unwrap();
        store
            .set_alphabetical_sort(&NavId::Filter(filter), false)
            .unwrap();
        let reopened = Store::open(store.path.clone()).unwrap();
        assert_eq!(
            reopened
                .alphabetical_sort_preferences()
                .unwrap()
                .get(&NavId::Project("project-server".into())),
            Some(&false)
        );
        assert_eq!(
            reopened
                .alphabetical_sort_preferences()
                .unwrap()
                .get(&NavId::Filter("filter-server".into())),
            Some(&false)
        );
        assert_eq!(reopened.outbox_len().unwrap(), queued);
    }

    #[test]
    fn canonical_inbox_adopts_placeholder_sort_without_overwriting_an_explicit_choice() {
        for canonical_choice in [None, Some(false)] {
            let store = store();
            store
                .set_alphabetical_sort(&NavId::Project("inbox".into()), true)
                .unwrap();
            if let Some(choice) = canonical_choice {
                store
                    .set_alphabetical_sort(&NavId::Project("canonical".into()), choice)
                    .unwrap();
            }
            let mut inbox = remote_project("canonical", "Inbox");
            inbox.is_inbox_project = true;
            store.merge_remote(&[inbox], &[], &[], &[]).unwrap();
            let choices = store.alphabetical_sort_preferences().unwrap();
            assert_eq!(
                choices.get(&NavId::Project("canonical".into())),
                Some(&canonical_choice.unwrap_or(true))
            );
            assert!(!choices.contains_key(&NavId::Project("inbox".into())));
        }
    }

    #[test]
    fn completed_visibility_is_namespaced_and_follows_project_and_filter_aliases() {
        let store = store();
        for (nav, value) in [
            (NavId::Project("today".into()), true),
            (NavId::Filter("today".into()), false),
            (NavId::Today, false),
            (NavId::Upcoming, true),
        ] {
            store.set_completed_task_visibility(&nav, value).unwrap();
        }
        let choices = store.completed_task_visibility().unwrap();
        assert_eq!(choices.len(), 4);
        assert_eq!(choices.get(&NavId::Project("today".into())), Some(&true));
        assert_eq!(choices.get(&NavId::Filter("today".into())), Some(&false));
        assert_eq!(choices.get(&NavId::Today), Some(&false));
        assert_eq!(choices.get(&NavId::Upcoming), Some(&true));
        let project = store.add_project("Work").unwrap();
        let filter = store.add_filter("Work", "all", true).unwrap();
        let queued = store.outbox_len().unwrap();
        store
            .set_completed_task_visibility(&NavId::Project(project.clone()), true)
            .unwrap();
        store
            .set_completed_task_visibility(&NavId::Filter(filter.clone()), true)
            .unwrap();
        store
            .replace_project_id(&project, "project-server")
            .unwrap();
        store.replace_filter_id(&filter, "filter-server").unwrap();
        let choices = store.completed_task_visibility().unwrap();
        assert_eq!(
            choices.get(&NavId::Project("project-server".into())),
            Some(&true)
        );
        assert_eq!(
            choices.get(&NavId::Filter("filter-server".into())),
            Some(&true)
        );
        assert!(!choices.contains_key(&NavId::Project(project.clone())));
        assert!(!choices.contains_key(&NavId::Filter(filter.clone())));
        store
            .set_completed_task_visibility(&NavId::Project(project), false)
            .unwrap();
        store
            .set_completed_task_visibility(&NavId::Filter(filter), false)
            .unwrap();
        let reopened = Store::open(store.path.clone()).unwrap();
        assert_eq!(
            reopened
                .completed_task_visibility()
                .unwrap()
                .get(&NavId::Project("project-server".into())),
            Some(&false)
        );
        assert_eq!(
            reopened
                .completed_task_visibility()
                .unwrap()
                .get(&NavId::Filter("filter-server".into())),
            Some(&false)
        );
        assert_eq!(reopened.outbox_len().unwrap(), queued);
    }

    #[test]
    fn canonical_inbox_adopts_placeholder_visibility_without_overwriting_an_explicit_choice() {
        for canonical_choice in [None, Some(false)] {
            let store = store();
            store
                .set_completed_task_visibility(&NavId::Project("inbox".into()), true)
                .unwrap();
            if let Some(choice) = canonical_choice {
                store
                    .set_completed_task_visibility(&NavId::Project("canonical".into()), choice)
                    .unwrap();
            }
            let mut inbox = remote_project("canonical", "Inbox");
            inbox.is_inbox_project = true;
            store.merge_remote(&[inbox], &[], &[], &[]).unwrap();
            let choices = store.completed_task_visibility().unwrap();
            assert_eq!(
                choices.get(&NavId::Project("canonical".into())),
                Some(&canonical_choice.unwrap_or(true))
            );
            assert!(!choices.contains_key(&NavId::Project("inbox".into())));
        }
    }

    fn remote_task(id: &str, parent: Option<&str>) -> RemoteTask {
        serde_json::from_value(serde_json::json!({"id": id, "project_id": "inbox", "parent_id": parent, "content": id})).unwrap()
    }

    #[test]
    fn calendar_preview_anchors_survive_restart_and_remote_or_filter_confirmation() {
        use chrono::Datelike;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calendar.db");
        let store = Store::open(&path).unwrap();
        let mut task = remote_task("calendar", None);
        let origin = Local::now().date_naive().with_day(10).unwrap();
        task.due = Some(Due {
            string: Some("every 3 months".into()),
            date: Some(origin.format("%F").to_string()),
            is_recurring: true,
            ..Due::default()
        });
        store.merge_remote(&[], &[task.clone()], &[], &[]).unwrap();
        store.set_task_completed("calendar", true).unwrap();
        let preview = store.task("calendar").unwrap().unwrap().due.unwrap();
        assert_eq!(preview.preview_anchor.as_ref().unwrap().origin, origin);
        let entry = store.claim_next_outbox().unwrap().unwrap();
        store.finish_outbox(entry.seq).unwrap();
        drop(store);
        let store = Store::open(path).unwrap();
        assert_eq!(
            store.task("calendar").unwrap().unwrap().due.as_ref(),
            Some(&preview)
        );
        task.due = Some(preview.clone());
        task.due.as_mut().unwrap().preview_anchor = None;
        store.merge_remote(&[], &[task.clone()], &[], &[]).unwrap();
        assert_eq!(
            store.task("calendar").unwrap().unwrap().due.as_ref(),
            Some(&preview)
        );
        store
            .replace_filter_membership("cached-filter", &[task.clone()])
            .unwrap();
        assert_eq!(
            store.task("calendar").unwrap().unwrap().due.as_ref(),
            Some(&preview)
        );
        task.due.as_mut().unwrap().date = Some("2030-05-20".into());
        store.merge_remote(&[], &[task], &[], &[]).unwrap();
        assert!(
            store
                .task("calendar")
                .unwrap()
                .unwrap()
                .due
                .unwrap()
                .preview_anchor
                .is_none()
        );
    }

    #[test]
    fn claimed_creations_and_due_updates_are_immutable_across_restart() {
        let store = store();
        let id = store.add_project("First").unwrap();
        let sent = store.claim_next_outbox().unwrap().unwrap();
        store.rename_project(&id, "Second").unwrap();
        store.replace_project_id(&id, "remote-project").unwrap();
        store.finish_outbox(sent.seq).unwrap();
        let queued = store.outbox().unwrap();
        assert_eq!(queued.len(), 1);
        assert!(
            matches!(&queued[0].operation, Operation::UpdateProject { name } if name == "Second")
        );
        assert_eq!(queued[0].entity_id, "remote-project");
        store.finish_outbox(queued[0].seq).unwrap();
        store
            .merge_remote(&[], &[remote_task("task", None)], &[], &[])
            .unwrap();
        store.update_due("task", "tomorrow").unwrap();
        let sent = store.claim_next_outbox().unwrap().unwrap();
        store.update_due("task", "next week").unwrap();
        let reopened = Store::open(store.path.clone()).unwrap();
        assert_eq!(reopened.outbox().unwrap().len(), 2);
        assert_eq!(
            reopened.claim_next_outbox().unwrap().unwrap().uuid,
            sent.uuid
        );
        reopened.finish_outbox(sent.seq).unwrap();
        assert!(
            matches!(reopened.next_outbox().unwrap().unwrap().operation, Operation::UpdateDue { due_string } if due_string == "next week")
        );
    }

    #[test]
    fn undo_of_claimed_delete_recreates_tree_without_retargeting_in_flight_delete() {
        let store = store();
        store
            .merge_remote(
                &[],
                &[
                    remote_task("parent", None),
                    remote_task("child", Some("parent")),
                ],
                &[],
                &[],
            )
            .unwrap();
        let snapshots = store.delete_task_tree("parent").unwrap();
        let sent = store.claim_next_outbox().unwrap().unwrap();
        let restored = store.restore_deleted_tasks(&snapshots).unwrap();
        assert_ne!(restored[0].id, "parent");
        assert_eq!(store.task("parent").unwrap().unwrap().id, restored[0].id);
        let reopened = Store::open(store.path.clone()).unwrap();
        assert_eq!(reopened.next_outbox().unwrap().unwrap().entity_id, "parent");
        reopened.finish_outbox(sent.seq).unwrap();
        let mut deleted = remote_task("parent", None);
        deleted.is_deleted = true;
        reopened.merge_remote(&[], &[deleted], &[], &[]).unwrap();
        assert!(reopened.task(&restored[0].id).unwrap().is_some());
        assert_eq!(
            reopened
                .task("child")
                .unwrap()
                .unwrap()
                .parent_id
                .as_deref(),
            Some(restored[0].id.as_str())
        );
        let mut parsed = remote_task("new-parent", None);
        parsed.project_id = "inbox".into();
        reopened.replace_task_id(&restored[0].id, &parsed).unwrap();
        assert_eq!(reopened.task("parent").unwrap().unwrap().id, "new-parent");
    }

    #[test]
    fn remote_writebacks_preserve_all_newer_local_fields() {
        let store = store();
        let inbox = store.project("inbox").unwrap().unwrap();
        let id = store.add_task("Original", &inbox).unwrap();
        store.edit_task(&id, "Newest", "Local description").unwrap();
        store.update_labels(&id, &["Local".into()]).unwrap();
        store.update_due(&id, "next week").unwrap();
        store.set_task_completed(&id, true).unwrap();
        store
            .replace_task_id(&id, &remote_task("remote", None))
            .unwrap();
        let current = store.task(&id).unwrap().unwrap();
        assert_eq!(current.content, "Newest");
        assert_eq!(current.labels, ["Local"]);
        assert!(current.checked);
        assert_eq!(
            current.due.as_ref().unwrap().string.as_deref(),
            Some("next week")
        );
        let mut old = remote_task("remote", None);
        old.checked = true;
        store.merge_completed_tasks(&[old]).unwrap();
        assert_eq!(store.task(&id).unwrap().unwrap(), current);
        let mut parsed_edit = current.clone();
        parsed_edit.labels.clear();
        parsed_edit.due = None;
        let edit_seq = store
            .outbox()
            .unwrap()
            .iter()
            .find(|entry| matches!(entry.operation, Operation::QuickEdit { .. }))
            .unwrap()
            .seq;
        store
            .apply_synced_task_edit(&parsed_edit, edit_seq)
            .unwrap();
        assert_eq!(store.task(&id).unwrap().unwrap(), current);
    }

    #[test]
    fn tree_moves_completions_and_reopening_are_local_and_durable() {
        let store = store();
        store
            .merge_remote(
                &[remote_project("destination", "Destination")],
                &[
                    remote_task("root", None),
                    remote_task("child", Some("root")),
                    remote_task("grandchild", Some("child")),
                ],
                &[],
                &[],
            )
            .unwrap();
        store.move_task("root", "destination").unwrap();
        for id in ["root", "child", "grandchild"] {
            assert_eq!(store.task(id).unwrap().unwrap().project_id, "destination");
        }
        store.set_task_completed("root", true).unwrap();
        for id in ["root", "child", "grandchild"] {
            assert!(store.task(id).unwrap().unwrap().checked);
        }
        store.set_task_completed("grandchild", false).unwrap();
        for id in ["root", "child", "grandchild"] {
            assert!(!store.task(id).unwrap().unwrap().checked);
        }
    }

    #[test]
    fn snapshots_restore_priority_order_and_exact_due_date() {
        let store = store();
        let original = remote_task("task", None);
        store.merge_remote(&[], &[original], &[], &[]).unwrap();
        let mut snapshot = store.task("task").unwrap().unwrap();
        snapshot.priority = 4;
        snapshot.child_order = 7;
        snapshot.due = Some(Due {
            string: Some("tomorrow".into()),
            date: Some("2026-10-14".into()),
            ..Due::default()
        });
        store.apply_task_snapshot(&snapshot).unwrap();
        let queued = store.outbox().unwrap();
        assert!(
            queued
                .iter()
                .any(|entry| matches!(entry.operation, Operation::UpdatePriority { priority: 4 }))
        );
        assert!(
            queued
                .iter()
                .any(|entry| matches!(&entry.operation, Operation::RestoreDue { due: Some(due) } if due.date.as_deref() == Some("2026-10-14")))
        );
        assert!(
            queued
                .iter()
                .any(|entry| matches!(&entry.operation, Operation::OrderResources { plans } if plans[0].positions[0].child_order == 7))
        );
    }

    #[test]
    fn multi_task_snapshot_restoration_rolls_back_as_a_unit() {
        let store = store();
        store
            .merge_remote(&[], &[remote_task("task", None)], &[], &[])
            .unwrap();
        let before = store.task("task").unwrap().unwrap();
        let mut changed = before.clone();
        changed.content = "Changed".into();
        let mut missing = before.clone();
        missing.id = "missing".into();
        assert!(
            store
                .apply_task_snapshots(&[changed, missing], None)
                .is_err()
        );
        assert_eq!(store.task("task").unwrap().unwrap(), before);
        assert_eq!(store.outbox_len().unwrap(), 0);
    }

    #[test]
    fn mapping_a_child_does_not_undo_a_pending_parent_completion() {
        let store = store();
        let inbox = store.project("inbox").unwrap().unwrap();
        let parent = store.add_task("Parent", &inbox).unwrap();
        let child = store.add_child_task("Child", &inbox, &parent).unwrap();
        store.set_task_completed(&parent, true).unwrap();
        let parent_add = store.claim_next_outbox().unwrap().unwrap();
        store
            .replace_task_id(&parent, &remote_task("remote-parent", None))
            .unwrap();
        store.finish_outbox(parent_add.seq).unwrap();
        let child_add = store.claim_next_outbox().unwrap().unwrap();
        store
            .replace_task_id(&child, &remote_task("remote-child", Some("remote-parent")))
            .unwrap();
        store.finish_outbox(child_add.seq).unwrap();
        assert!(store.task(&child).unwrap().unwrap().checked);
    }

    #[test]
    fn completed_tree_restoration_preserves_assignments_and_attaches_children_before_completion() {
        let store = store();
        store
            .merge_collaborators(&[RemoteCollaborator {
                id: "person".into(),
                full_name: "Ada".into(),
            }])
            .unwrap();
        let mut parent = remote_task("parent", None);
        parent.checked = true;
        parent.responsible_uid = Some("person".into());
        let mut child = remote_task("child", Some("parent"));
        child.checked = true;
        child.responsible_uid = Some("person".into());
        store.merge_remote(&[], &[parent, child], &[], &[]).unwrap();
        let snapshots = store.delete_task_tree("parent").unwrap();
        let sent = store.claim_next_outbox().unwrap().unwrap();
        store.finish_outbox(sent.seq).unwrap();
        let restored = store.restore_deleted_tasks(&snapshots).unwrap();
        let queued = store.outbox().unwrap();
        let last_creation = queued
            .iter()
            .rposition(|entry| matches!(entry.operation, Operation::QuickAdd { .. }))
            .unwrap();
        let first_completion = queued
            .iter()
            .position(|entry| matches!(entry.operation, Operation::RestoreCompletion { .. }))
            .unwrap();
        assert!(first_completion > last_creation);
        assert_eq!(queued.last().unwrap().entity_id, restored[0].id);
        assert_eq!(
            queued
                .iter()
                .filter(|entry| matches!(&entry.operation, Operation::UpdateAssignee { responsible_uid: Some(uid) } if uid == "person"))
                .count(),
            2
        );
        store
            .replace_task_id(&restored[0].id, &remote_task("new-parent", None))
            .unwrap();
        assert_eq!(
            store.task("parent").unwrap().unwrap().assignee.as_deref(),
            Some("Ada")
        );
    }

    #[test]
    fn connections_are_reused_per_thread_and_nested_calls_stay_independent() {
        let store = store();
        // A temporary table belongs to one connection, so finding it again
        // proves the next call reused it instead of opening another.
        {
            let conn = store.connect().unwrap();
            conn.execute_batch("CREATE TEMP TABLE reuse_probe(id INTEGER)")
                .unwrap();
        }
        let conn = store.connect().unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM temp.reuse_probe", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );

        // While that handle is alive a nested call must get its own
        // connection, so an inner call can never join an outer transaction.
        let nested = store.connect().unwrap();
        assert!(
            nested
                .query_row("SELECT count(*) FROM temp.reuse_probe", [], |row| row
                    .get::<_, i64>(0))
                .is_err()
        );
    }

    #[test]
    fn concurrent_connection_churn_between_threads_does_not_deadlock() {
        // Opening a connection takes SQLite's global VFS lock before a
        // per-inode lock, while closing one takes them in the opposite order.
        // Overlapping an open with a close used to wedge both threads for good.
        let store = store();
        store
            .merge_remote(&[remote_project("project", "Project")], &[], &[], &[])
            .unwrap();
        let (finished, completions) = std::sync::mpsc::channel();
        for worker in 0..2 {
            let store = store.clone();
            let finished = finished.clone();
            std::thread::spawn(move || {
                for round in 0..100 {
                    store.projects().unwrap();
                    if worker == 0 {
                        store.set_meta("churn", &round.to_string()).unwrap();
                    }
                    // A short-lived thread opens a connection and closes it
                    // again on exit, racing the other worker's statements.
                    let opener = store.clone();
                    std::thread::spawn(move || opener.projects().unwrap())
                        .join()
                        .unwrap();
                }
                let _ = finished.send(());
            });
        }
        // Never join a possibly deadlocked thread: fail on a deadline instead
        // of hanging the whole test run.
        for _ in 0..2 {
            completions
                .recv_timeout(std::time::Duration::from_secs(60))
                .expect("concurrent connection churn deadlocked");
        }
        assert_eq!(store.projects().unwrap().len(), 2);
    }

    #[test]
    fn contention_is_bounded_and_a_failed_mutation_never_partially_commits() {
        let store = store();
        store
            .merge_remote(&[remote_project("project", "Original")], &[], &[], &[])
            .unwrap();
        let writer = store.connect().unwrap();
        let lock = Transaction::new_unchecked(&writer, TransactionBehavior::Immediate).unwrap();
        let started = std::time::Instant::now();
        assert!(store.rename_project("project", "Not committed").is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(store.project("project").unwrap().unwrap().name, "Original");
        lock.rollback().unwrap();
        assert_eq!(store.outbox_len().unwrap(), 0);
        store.rename_project("project", "Committed").unwrap();
        assert_eq!(store.project("project").unwrap().unwrap().name, "Committed");
    }

    #[test]
    fn a_late_recreated_local_resource_is_claimed_before_its_older_dependencies() {
        let store = store();
        let inbox = store.project("inbox").unwrap().unwrap();
        let id = store.add_task("Task", &inbox).unwrap();
        store.update_labels(&id, &["Local".into()]).unwrap();
        let creation = store.claim_next_outbox().unwrap().unwrap();
        store.finish_outbox(creation.seq).unwrap();
        let snapshots = store.delete_task_tree(&id).unwrap();
        store.restore_deleted_tasks(&snapshots).unwrap();
        let next = store.claim_next_outbox().unwrap().unwrap();
        assert!(matches!(next.operation, Operation::QuickAdd { .. }));
        store.map_created_task_id(&id, "server").unwrap();
        store.finish_outbox(next.seq).unwrap();
        assert!(matches!(
            store.claim_next_outbox().unwrap().unwrap().operation,
            Operation::UpdateLabels { .. }
        ));
    }

    #[test]
    fn full_snapshots_prune_missing_entities_but_preserve_pending_and_history() {
        let store = store();
        let mut history = remote_task("history", None);
        history.checked = true;
        store
            .merge_remote(
                &[remote_project("gone-project", "Gone")],
                &[
                    remote_task("gone", None),
                    remote_task("pending", None),
                    history,
                ],
                &[],
                &[remote_filter("gone-filter", "Gone", "today", true)],
            )
            .unwrap();
        store.update_labels("pending", &["local".into()]).unwrap();
        store
            .merge_remote_snapshot(&[], &[], &[], &[], true, Some("new-token"))
            .unwrap();
        assert!(store.task("gone").unwrap().is_none());
        assert!(store.project("gone-project").unwrap().is_none());
        assert!(store.filter("gone-filter").unwrap().is_none());
        assert!(store.task("pending").unwrap().is_some());
        assert!(store.task("history").unwrap().is_some());
        assert_eq!(store.sync_token().unwrap(), "new-token");
    }

    fn team_move_fixture() -> Store {
        let store = store();
        let mut team = remote_project("team", "Team");
        team.workspace_id = Some("workspace".into());
        let mut root = remote_task("root", None);
        root.project_id = "team".into();
        let mut child = remote_task("child", Some("root"));
        child.project_id = "team".into();
        store
            .merge_remote(
                &[team, remote_project("personal", "Personal")],
                &[root, child, remote_task("other", None)],
                &[],
                &[],
            )
            .unwrap();
        store
    }

    #[test]
    fn rejected_move_correction_unblocks_followups_without_erasing_unrelated_rejections() {
        let store = team_move_fixture();
        store.move_task("root", "personal").unwrap();
        let failed = store.claim_next_outbox().unwrap().unwrap();
        store
            .fail_outbox(failed.seq, "Moving from a workspace is not implemented.")
            .unwrap();
        store.update_labels("root", &["Keep".into()]).unwrap();
        store.update_due("other", "invalid").unwrap();
        let other = store.claim_next_outbox().unwrap().unwrap();
        assert_eq!(other.entity_id, "other");
        store.fail_outbox(other.seq, "Unrelated due error").unwrap();
        assert!(
            store
                .task_move_restriction("root", "personal")
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .task_move_restriction("root", "team")
                .unwrap()
                .is_none()
        );
        store.move_task("root", "team").unwrap();
        assert_eq!(
            store.outbox_error().unwrap().as_deref(),
            Some("Unrelated due error")
        );
        assert_eq!(store.task("root").unwrap().unwrap().labels, ["Keep"]);
        assert_eq!(store.task("child").unwrap().unwrap().project_id, "team");
        assert!(store.outbox().unwrap().iter().all(|entry| entry.seq != failed.seq
            && !matches!(&entry.operation,Operation::OrderResources{plans} if plans.iter().any(|plan|matches!(&plan.scope,OrderScope::Tasks{project_id,..} if project_id=="personal")))));
        assert!(matches!(
            store.claim_next_outbox().unwrap().unwrap().operation,
            Operation::UpdateLabels { .. }
        ));
    }

    #[test]
    fn a_corrected_hierarchy_change_supersedes_its_confirmed_rejection() {
        let store = team_move_fixture();
        store.set_task_parent("child", None).unwrap();
        let failed = store.claim_next_outbox().unwrap().unwrap();
        assert!(matches!(
            failed.operation,
            Operation::MoveTaskParent {
                parent_id: None,
                ..
            }
        ));
        store.set_task_parent("child", Some("root")).unwrap();
        store
            .fail_outbox(failed.seq, "Rejected hierarchy change")
            .unwrap();

        assert!(store.outbox_error().unwrap().is_none());
        let next = store.claim_next_outbox().unwrap().unwrap();
        assert!(
            matches!(&next.operation, Operation::MoveTaskParent { parent_id: Some(parent), .. } if parent == "root")
        );
        assert_ne!(next.uuid, failed.uuid);
        assert_eq!(
            store.task("child").unwrap().unwrap().parent_id.as_deref(),
            Some("root")
        );
    }

    #[test]
    fn undo_of_a_rejected_move_removes_its_blocker_and_old_placement() {
        let store = team_move_fixture();
        let original = store.task("root").unwrap().unwrap();
        store.move_task("root", "personal").unwrap();
        let failed = store.claim_next_outbox().unwrap().unwrap();
        store
            .fail_outbox(failed.seq, "Forbidden workspace move")
            .unwrap();
        store.apply_task_snapshot(&original).unwrap();
        assert!(store.outbox_error().unwrap().is_none());
        let next = store.claim_next_outbox().unwrap().unwrap();
        assert!(matches!(next.operation,Operation::MoveTask{project_id} if project_id=="team"));
        assert_ne!(next.uuid, failed.uuid);
        assert_eq!(store.task("child").unwrap().unwrap().project_id, "team");
    }

    #[test]
    fn correction_during_an_inflight_move_waits_for_its_confirmed_rejection() {
        let store = team_move_fixture();
        store.move_task("root", "personal").unwrap();
        let inflight = store.claim_next_outbox().unwrap().unwrap();
        store.move_task("root", "team").unwrap();
        assert_eq!(
            store.claim_next_outbox().unwrap().unwrap().uuid,
            inflight.uuid
        );
        assert!(
            matches!(store.next_outbox().unwrap().unwrap().operation,Operation::MoveTask{project_id} if project_id=="personal")
        );
        store
            .fail_outbox(inflight.seq, "Forbidden workspace move")
            .unwrap();
        assert!(store.outbox_error().unwrap().is_none());
        let next = store.claim_next_outbox().unwrap().unwrap();
        assert!(matches!(next.operation,Operation::MoveTask{project_id} if project_id=="team"));
        assert_ne!(next.uuid, inflight.uuid);
    }

    #[test]
    fn correcting_a_rejected_move_does_not_discard_a_possibly_sent_placement() {
        let store = team_move_fixture();
        store.move_task("root", "personal").unwrap();
        let failed = store.claim_next_outbox().unwrap().unwrap();
        let placement = store
            .outbox()
            .unwrap()
            .into_iter()
            .find(|entry| matches!(entry.operation, Operation::OrderResources { .. }))
            .unwrap();
        store
            .connect()
            .unwrap()
            .execute(
                "UPDATE outbox SET claimed=1,checkpoint=?2 WHERE seq=?1",
                params![
                    placement.seq,
                    r#"{"keys_done":[false],"keys_writes":[{"command":"item_update","id":"root","field":"order_key","key":"a1"}]}"#
                ],
            )
            .unwrap();
        store
            .fail_outbox(failed.seq, "Confirmed move rejection")
            .unwrap();
        store.move_task("root", "team").unwrap();
        let retained = store.next_outbox().unwrap().unwrap();
        assert_eq!(retained.seq, placement.seq);
        assert_eq!(retained.uuid, placement.uuid);
        assert_eq!(retained.checkpoint["keys_done"], serde_json::json!([false]));
    }

    #[test]
    fn rejected_operations_do_not_block_unrelated_entities_and_corrections_recover() {
        let store = store();
        store
            .merge_remote(
                &[],
                &[remote_task("first", None), remote_task("second", None)],
                &[],
                &[],
            )
            .unwrap();
        store.update_due("first", "invalid").unwrap();
        let sent = store.claim_next_outbox().unwrap().unwrap();
        store.fail_outbox(sent.seq, "Invalid due date").unwrap();
        store.update_labels("second", &["updated".into()]).unwrap();
        assert_eq!(
            store.claim_next_outbox().unwrap().unwrap().entity_id,
            "second"
        );
        store.update_due("first", "tomorrow").unwrap();
        assert_eq!(
            store.claim_next_outbox().unwrap().unwrap().entity_id,
            "second"
        );
        assert!(store.outbox_error().unwrap().is_none());
        assert!(
            store
                .outbox()
                .unwrap()
                .iter()
                .all(|entry| entry.uuid != sent.uuid)
        );
    }

    #[test]
    fn canonical_inbox_remaps_queued_fallbacks_and_account_changes_are_rejected() {
        let store = store();
        let inbox = store.project("inbox").unwrap().unwrap();
        store.add_task("Offline", &inbox).unwrap();
        let mut canonical = remote_project("canonical", "Inbox");
        canonical.is_inbox_project = true;
        store.merge_remote(&[canonical], &[], &[], &[]).unwrap();
        assert!(
            matches!(store.next_outbox().unwrap().unwrap().operation, Operation::QuickAdd { project_id, .. } if project_id == "canonical")
        );
        assert_eq!(store.project("inbox").unwrap().unwrap().id, "canonical");
        assert!(store.associate_account("account-a", None).is_err());
        assert!(store.meta("account_id").unwrap().is_none());
        store
            .associate_account("account-a", Some("canonical"))
            .unwrap();
        assert!(
            store
                .associate_account("account-b", Some("another-inbox"))
                .is_err()
        );
        assert_eq!(
            store.meta("account_id").unwrap().as_deref(),
            Some("account-a")
        );
    }

    #[test]
    fn active_recurring_resources_are_not_archived_by_a_historical_completion_timestamp() {
        let store = store();
        let mut task = remote_task("recurring", None);
        task.completed_at = Some("2026-10-17T10:00:00Z".into());
        task.due = Some(Due {
            string: Some("every day".into()),
            is_recurring: true,
            ..Due::default()
        });
        store.merge_remote(&[], &[task], &[], &[]).unwrap();
        assert!(!store.task("recurring").unwrap().unwrap().checked);
        assert_eq!(
            store
                .tasks_for(&NavId::Project("inbox".into()))
                .unwrap()
                .len(),
            1
        );
    }

    fn remote_project(id: &str, name: &str) -> RemoteProject {
        RemoteProject {
            id: id.into(),
            name: name.into(),
            parent_id: None,
            child_order: 1,
            workspace_id: None,
            is_inbox_project: false,
            shared: false,
            can_assign_tasks: false,
            is_deleted: false,
            is_archived: false,
        }
    }

    #[test]
    fn local_project_add_and_rename_share_one_pending_operation() {
        let store = store();
        let id = store.add_project("Initial").unwrap();
        store.rename_project(&id, "Corrected").unwrap();

        assert_eq!(store.project(&id).unwrap().unwrap().name, "Corrected");
        let outbox = store.outbox().unwrap();
        assert_eq!(outbox.len(), 1);
        assert!(matches!(
            &outbox[0].operation,
            Operation::AddProject { name } if name == "Corrected"
        ));

        let project = store.project(&id).unwrap().unwrap();
        let task_id = store.add_task("Task", &project).unwrap();
        store.replace_project_id(&id, "remote-project").unwrap();
        assert_eq!(store.project(&id).unwrap().unwrap().id, "remote-project");
        assert_eq!(
            store.task(&task_id).unwrap().unwrap().project_id,
            "remote-project"
        );
        assert!(store.outbox().unwrap().iter().any(|entry| matches!(
            &entry.operation,
            Operation::QuickAdd { project_id, .. } if project_id == "remote-project"
        )));
    }

    #[test]
    fn pending_project_rename_survives_remote_refresh_and_is_coalesced() {
        let store = store();
        store
            .merge_remote(&[remote_project("p", "Remote")], &[], &[], &[])
            .unwrap();
        store.rename_project("p", "Local").unwrap();
        store.rename_project("p", "Newest").unwrap();
        store
            .merge_remote(&[remote_project("p", "Stale")], &[], &[], &[])
            .unwrap();

        assert_eq!(store.project("p").unwrap().unwrap().name, "Newest");
        let outbox = store.outbox().unwrap();
        assert_eq!(outbox.len(), 1);
        assert!(matches!(
            outbox[0].operation,
            Operation::UpdateProject { .. }
        ));
    }

    #[test]
    fn local_filter_add_and_correction_share_one_pending_operation() {
        let store = store();
        let id = store.add_filter("Initial", "invalid", true).unwrap();
        store
            .update_filter(&id, "Corrected", "today & p1", false)
            .unwrap();

        let filters = store.filters().unwrap();
        assert_eq!(filters.len(), 1);
        assert_eq!(filters[0].name, "Corrected");
        assert!(!filters[0].is_favorite);
        let outbox = store.outbox().unwrap();
        assert_eq!(outbox.len(), 1);
        assert!(matches!(
            &outbox[0].operation,
            Operation::AddFilter { name, query, is_favorite }
                if name == "Corrected" && query == "today & p1" && !is_favorite
        ));

        store.replace_filter_id(&id, "remote-filter").unwrap();
        assert_eq!(store.filter(&id).unwrap().unwrap().id, "remote-filter");
        assert_eq!(store.outbox().unwrap()[0].entity_id, "remote-filter");
    }

    #[test]
    fn pending_filter_edit_survives_remote_refresh_and_is_coalesced() {
        let store = store();
        store
            .merge_remote(
                &[],
                &[],
                &[],
                &[remote_filter("f", "Remote", "today", true)],
            )
            .unwrap();
        store.update_filter("f", "Local", "overdue", false).unwrap();
        store
            .update_filter("f", "Newest", "tomorrow", true)
            .unwrap();
        store
            .merge_remote(
                &[],
                &[],
                &[],
                &[remote_filter("f", "Stale", "today", false)],
            )
            .unwrap();

        let filter = store.filter("f").unwrap().unwrap();
        assert_eq!(filter.name, "Newest");
        assert_eq!(filter.query, "tomorrow");
        assert!(filter.is_favorite);
        let outbox = store.outbox().unwrap();
        assert_eq!(outbox.len(), 1);
        assert!(matches!(
            outbox[0].operation,
            Operation::UpdateFilter { .. }
        ));
    }

    #[test]
    fn migrates_legacy_database_without_losing_cached_data() {
        let dir = tempdir().unwrap().keep();
        let path = dir.join("legacy.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE projects (
               id TEXT PRIMARY KEY, name TEXT NOT NULL, position INTEGER NOT NULL,
               is_inbox INTEGER NOT NULL, is_shared INTEGER NOT NULL, workspace_id TEXT,
               can_assign_tasks INTEGER NOT NULL, team_override INTEGER, group_label TEXT NOT NULL,
               group_override TEXT
             );
             CREATE TABLE tasks (
               id TEXT PRIMARY KEY, project_id TEXT NOT NULL, content TEXT NOT NULL,
               description TEXT NOT NULL, due TEXT, priority INTEGER NOT NULL,
               position INTEGER NOT NULL, completed INTEGER NOT NULL, labels TEXT NOT NULL
             );
             CREATE TABLE filters (id TEXT PRIMARY KEY, name TEXT NOT NULL, query TEXT NOT NULL, position INTEGER NOT NULL);
             CREATE TABLE filter_tasks (filter_id TEXT NOT NULL, task_id TEXT NOT NULL, PRIMARY KEY(filter_id,task_id));
             CREATE TABLE operations (id INTEGER PRIMARY KEY AUTOINCREMENT, action TEXT NOT NULL, entity_id TEXT NOT NULL, payload TEXT NOT NULL);
             INSERT INTO projects VALUES('old-inbox','Inbox',0,1,0,NULL,0,NULL,'',NULL);
             INSERT INTO projects VALUES('p','Shared',1,0,1,'w',1,2,'','third');
             INSERT INTO tasks VALUES('t','p','Legacy task','description','tomorrow',4,7,0,'[\"Work\"]');
             INSERT INTO filters VALUES('f','Important','p1',3);
             INSERT INTO filter_tasks VALUES('f','t');",
        )
        .unwrap();
        drop(conn);

        let store = Store::open(path).unwrap();
        assert_eq!(
            store
                .projects()
                .unwrap()
                .iter()
                .filter(|p| p.is_inbox)
                .count(),
            1
        );
        assert_eq!(store.project("p").unwrap().unwrap().space(), 3);
        let task = store
            .tasks_for(&NavId::Project("p".into()))
            .unwrap()
            .remove(0);
        assert_eq!(task.labels, ["Work"]);
        assert_eq!(task.due.unwrap().display(), Some("tomorrow"));
        assert_eq!(store.favorite_filters().unwrap()[0].name, "Important");
    }

    #[test]
    fn assignee_migration_requests_one_full_refresh() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("todoist-tui.db");
        let store = Store::open(path.clone()).unwrap();
        store.set_sync_token("incremental-token").unwrap();
        drop(store);

        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", 7).unwrap();
        drop(conn);

        let migrated = Store::open(path).unwrap();
        assert_eq!(migrated.sync_token().unwrap(), "*");
    }

    #[test]
    fn starts_with_exactly_one_inbox() {
        let store = store();
        let rows = store.nav_rows(false).unwrap();
        assert!(matches!(&rows[0], NavRow::Item { name, is_inbox: true, .. } if name == "Inbox"));
        assert!(matches!(&rows[1], NavRow::Item { id: NavId::Today, name, .. } if name == "Today"));
        assert!(
            matches!(&rows[2], NavRow::Item { id: NavId::Upcoming, name, .. } if name == "Upcoming")
        );
        assert_eq!(
            store
                .projects()
                .unwrap()
                .iter()
                .filter(|p| p.is_inbox)
                .count(),
            1
        );
    }

    #[test]
    fn global_task_search_source_lists_active_tasks_without_completed_ones() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let active_id = store.add_task("Active task", &inbox).unwrap();
        let completed_id = store.add_task("Completed task", &inbox).unwrap();
        store.set_task_completed(&completed_id, true).unwrap();

        let tasks = store.tasks_for_search().unwrap();
        assert!(tasks.iter().any(|(task, project)| {
            task.id == active_id && !task.checked && project == "Inbox"
        }));
        assert!(!tasks.iter().any(|(task, _)| task.id == completed_id));
    }

    #[test]
    fn today_and_upcoming_are_offline_due_date_views() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let today = Local::now().date_naive();
        let overdue_id = store.add_task("Overdue", &inbox).unwrap();
        let today_id = store.add_task("Today", &inbox).unwrap();
        let upcoming_id = store.add_task("Upcoming", &inbox).unwrap();
        let last_visible_id = store.add_task("Last visible day", &inbox).unwrap();
        let outside_window_id = store.add_task("Outside window", &inbox).unwrap();
        store.add_task("No date", &inbox).unwrap();
        store
            .update_due(
                &overdue_id,
                &(today - chrono::Duration::days(1)).format("%F").to_string(),
            )
            .unwrap();
        store
            .update_due(&today_id, &today.format("%F").to_string())
            .unwrap();
        store
            .update_due(
                &upcoming_id,
                &(today + chrono::Duration::days(1)).format("%F").to_string(),
            )
            .unwrap();
        store
            .update_due(
                &last_visible_id,
                &(today + chrono::Duration::days(6)).format("%F").to_string(),
            )
            .unwrap();
        store
            .update_due(
                &outside_window_id,
                &(today + chrono::Duration::days(7)).format("%F").to_string(),
            )
            .unwrap();

        let today_tasks = store.tasks_for(&NavId::Today).unwrap();
        assert_eq!(
            today_tasks
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>(),
            [overdue_id.as_str(), today_id.as_str()]
        );
        let upcoming_tasks = store.tasks_for(&NavId::Upcoming).unwrap();
        assert_eq!(
            upcoming_tasks
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>(),
            [
                today_id.as_str(),
                upcoming_id.as_str(),
                last_visible_id.as_str()
            ]
        );

        let rows = store.nav_rows(false).unwrap();
        assert!(matches!(
            &rows[1],
            NavRow::Item {
                id: NavId::Today,
                count: 2,
                ..
            }
        ));
        assert!(matches!(
            &rows[2],
            NavRow::Item {
                id: NavId::Upcoming,
                count: 3,
                ..
            }
        ));
    }

    #[test]
    fn local_edit_and_outbox_commit_together() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let id = store.add_task("Buy milk tomorrow", &inbox).unwrap();
        store.update_labels(&id, &["Errands".into()]).unwrap();
        assert_eq!(
            store.tasks_for(&NavId::Project(inbox.id)).unwrap()[0].labels,
            ["Errands"]
        );
        assert_eq!(store.outbox().unwrap().len(), 2);
        assert_eq!(store.outbox_len().unwrap(), 2);
        assert!(matches!(
            store.next_outbox().unwrap().unwrap().operation,
            Operation::QuickAdd { .. }
        ));
    }

    #[test]
    fn subtasks_and_hierarchy_moves_are_applied_locally_and_queued() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let parent_id = store.add_task("Parent", &inbox).unwrap();
        let child_id = store.add_child_task("Child", &inbox, &parent_id).unwrap();
        let sibling_id = store.add_task("Sibling", &inbox).unwrap();

        assert_eq!(
            store.task(&child_id).unwrap().unwrap().parent_id.as_deref(),
            Some(parent_id.as_str())
        );
        assert!(matches!(
            store.outbox().unwrap()[1].operation,
            Operation::QuickAdd {
                parent_id: Some(ref id),
                ..
            } if id == &parent_id
        ));

        store.set_task_parent(&sibling_id, Some(&child_id)).unwrap();
        assert_eq!(
            store
                .task(&sibling_id)
                .unwrap()
                .unwrap()
                .parent_id
                .as_deref(),
            Some(child_id.as_str())
        );
        assert!(matches!(
            store.outbox().unwrap().iter().rev().nth(1).unwrap().operation,
            Operation::MoveTaskParent {
                parent_id: Some(ref id), ..
            } if id == &child_id
        ));
        assert!(
            store
                .set_task_parent(&parent_id, Some(&sibling_id))
                .unwrap_err()
                .to_string()
                .contains("own descendant")
        );

        store.set_task_parent(&sibling_id, None).unwrap();
        assert_eq!(store.task(&sibling_id).unwrap().unwrap().parent_id, None);
        assert!(matches!(
            store
                .outbox()
                .unwrap()
                .iter()
                .rev()
                .nth(1)
                .unwrap()
                .operation,
            Operation::MoveTaskParent {
                parent_id: None,
                ..
            }
        ));
    }

    #[test]
    fn corrected_due_date_replaces_the_pending_due_operation() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let id = store.add_task("Dated task", &inbox).unwrap();

        store.update_due(&id, "not a real date").unwrap();
        store.update_due(&id, "tomorrow at 9").unwrap();

        let due_updates = store
            .outbox()
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry.operation {
                Operation::UpdateDue { due_string } => Some(due_string),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(due_updates, ["tomorrow at 9"]);
    }

    #[test]
    fn task_edits_queue_the_complete_quick_add_expression() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let id = store.add_task("Original", &inbox).unwrap();

        store
            .edit_task(&id, "Buy milk tomorrow @errands p1", "Two bottles")
            .unwrap();

        let edit = store
            .outbox()
            .unwrap()
            .into_iter()
            .find_map(|entry| match entry.operation {
                Operation::QuickEdit {
                    expression,
                    description,
                    update_uuid,
                    move_uuid,
                    delete_uuid,
                } => Some((expression, description, update_uuid, move_uuid, delete_uuid)),
                _ => None,
            })
            .unwrap();
        assert_eq!(edit.0, "Buy milk tomorrow @errands p1");
        assert_eq!(edit.1, "Two bottles");
        assert!(!edit.2.is_empty());
        assert!(!edit.3.is_empty());
        assert!(!edit.4.is_empty());
    }

    #[test]
    fn an_older_synced_edit_does_not_overwrite_newer_local_text() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let id = store.add_task("Original", &inbox).unwrap();
        store
            .edit_task(&id, "First edit tomorrow", "First")
            .unwrap();
        store
            .edit_task(&id, "Second edit next week", "Second")
            .unwrap();
        let first_edit_seq = store
            .outbox()
            .unwrap()
            .into_iter()
            .find(|entry| matches!(entry.operation, Operation::QuickEdit { .. }))
            .unwrap()
            .seq;

        let mut parsed_first = store.task(&id).unwrap().unwrap();
        parsed_first.content = "First edit".into();
        parsed_first.description = "First".into();
        parsed_first.due = Some(Due {
            string: Some("tomorrow".into()),
            ..Due::default()
        });
        store
            .apply_synced_task_edit(&parsed_first, first_edit_seq)
            .unwrap();

        let current = store.task(&id).unwrap().unwrap();
        assert_eq!(current.content, "Second edit next week");
        assert_eq!(current.description, "Second");
        assert_eq!(current.due.unwrap().string.as_deref(), Some("tomorrow"));
    }

    #[test]
    fn reopening_store_discards_obsolete_pending_due_operations() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.db");
        let store = Store::open(&path).unwrap();
        let inbox = store.projects().unwrap().remove(0);
        let id = store.add_task("Dated task", &inbox).unwrap();
        let conn = store.connect().unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        queue(
            &tx,
            &id,
            Operation::UpdateDue {
                due_string: "invalid date".into(),
            },
        )
        .unwrap();
        queue(
            &tx,
            &id,
            Operation::UpdateDue {
                due_string: "tomorrow".into(),
            },
        )
        .unwrap();
        tx.commit().unwrap();
        drop(conn);
        drop(store);

        let reopened = Store::open(path).unwrap();
        let due_updates = reopened
            .outbox()
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry.operation {
                Operation::UpdateDue { due_string } => Some(due_string),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(due_updates, ["tomorrow"]);
    }

    #[test]
    fn completed_tasks_can_be_shown_and_reopened_offline() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let id = store.add_task("Finish release", &inbox).unwrap();

        store.set_task_completed(&id, true).unwrap();
        assert!(
            store
                .tasks_for(&NavId::Project(inbox.id.clone()))
                .unwrap()
                .is_empty()
        );
        let completed = store
            .tasks_for_view(&NavId::Project(inbox.id.clone()), true)
            .unwrap();
        assert_eq!(completed.len(), 1);
        assert!(completed[0].checked);

        store.set_task_completed(&id, false).unwrap();
        assert!(!store.tasks_for(&NavId::Project(inbox.id)).unwrap()[0].checked);
        let operations = store.outbox().unwrap();
        assert!(matches!(operations[1].operation, Operation::CompleteTask));
        assert!(matches!(operations[2].operation, Operation::UncompleteTask));
    }

    #[test]
    fn filter_response_for_an_old_query_or_favorite_state_is_not_applied() {
        let store = store();
        let cached = remote_task("cached", None);
        let fresh = remote_task("fresh", None);
        store
            .merge_remote(
                &[],
                std::slice::from_ref(&cached),
                &[],
                &[remote_filter("f", "Filter", "old", true)],
            )
            .unwrap();
        store.replace_filter_membership("f", &[cached]).unwrap();
        store.update_filter("f", "Filter", "new", true).unwrap();
        assert!(
            !store
                .replace_filter_membership_for_query("f", "old", std::slice::from_ref(&fresh))
                .unwrap()
        );
        assert!(store.task("fresh").unwrap().is_none());
        assert_eq!(
            store.tasks_for(&NavId::Filter("f".into())).unwrap()[0].id,
            "cached"
        );
        assert!(
            store
                .replace_filter_membership_for_query("f", "new", std::slice::from_ref(&fresh))
                .unwrap()
        );
        assert_eq!(
            store.tasks_for(&NavId::Filter("f".into())).unwrap()[0].id,
            "fresh"
        );
        store.update_filter("f", "Filter", "new", false).unwrap();
        assert!(
            !store
                .replace_filter_membership_for_query("f", "new", &[fresh])
                .unwrap()
        );
        assert!(
            store
                .tasks_for(&NavId::Filter("f".into()))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn filter_refresh_preserves_pending_task_and_descendant_membership_during_a_race() {
        let store = store();
        let root = remote_task("root", None);
        let child = remote_task("child", Some("root"));
        let other = remote_task("other", None);
        store
            .merge_remote(
                &[remote_project("destination", "Destination")],
                &[root.clone(), child.clone(), other.clone()],
                &[],
                &[remote_filter("f", "Filter", "all", true)],
            )
            .unwrap();
        store
            .replace_filter_membership("f", &[root, child])
            .unwrap();
        store.move_task("root", "destination").unwrap();
        store.update_labels("other", &["Local".into()]).unwrap();
        // This stale reply would remove the moving tree and add an edited task
        // that did not previously belong to this filter.
        store.replace_filter_membership("f", &[other]).unwrap();
        let members = store.tasks_for(&NavId::Filter("f".into())).unwrap();
        assert_eq!(
            members
                .iter()
                .map(|task| task.id.as_str())
                .collect::<HashSet<_>>(),
            HashSet::from(["root", "child"])
        );
        assert!(members.iter().all(|task| task.project_id == "destination"));
        assert_eq!(store.task("other").unwrap().unwrap().labels, ["Local"]);
    }

    #[test]
    fn filter_refresh_retains_cached_completed_membership() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let id = store.add_task("Filtered task", &inbox).unwrap();
        let conn = store.connect().unwrap();
        conn.execute(
            "INSERT INTO filters(id,name,query,is_favorite) VALUES('f','Favorite','today',1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO filter_tasks(filter_id,task_id) VALUES('f',?1)",
            [&id],
        )
        .unwrap();
        drop(conn);

        store.set_task_completed(&id, true).unwrap();
        store.replace_filter_membership("f", &[]).unwrap();
        let tasks = store
            .tasks_for_view(&NavId::Filter("f".into()), true)
            .unwrap();
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].checked);
    }

    #[test]
    fn moving_task_updates_local_project_and_queues_remote_move() {
        let store = store();
        store
            .merge_remote(
                &[RemoteProject {
                    id: "destination".into(),
                    name: "Destination".into(),
                    parent_id: None,
                    child_order: 1,
                    workspace_id: None,
                    is_inbox_project: false,
                    shared: false,
                    can_assign_tasks: false,
                    is_deleted: false,
                    is_archived: false,
                }],
                &[],
                &[],
                &[],
            )
            .unwrap();
        let inbox = store
            .projects()
            .unwrap()
            .into_iter()
            .find(|p| p.is_inbox)
            .unwrap();
        let task_id = store.add_task("Move me", &inbox).unwrap();
        store.move_task(&task_id, "destination").unwrap();
        assert!(
            store
                .tasks_for(&NavId::Project(inbox.id))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .tasks_for(&NavId::Project("destination".into()))
                .unwrap()[0]
                .id,
            task_id
        );
        assert!(matches!(
            store.outbox().unwrap().iter().rev().nth(1).unwrap().operation,
            Operation::MoveTask { ref project_id } if project_id == "destination"
        ));
    }

    #[test]
    fn task_reordering_updates_siblings_and_queues_complete_order() {
        let store = store();
        let inbox = store
            .projects()
            .unwrap()
            .into_iter()
            .find(|project| project.is_inbox)
            .unwrap();
        let first_id = store.add_task("First", &inbox).unwrap();
        let second_id = store.add_task("Second", &inbox).unwrap();

        store.reorder_task(&first_id, &second_id).unwrap();

        let tasks = store.tasks_for(&NavId::Project(inbox.id)).unwrap();
        assert_eq!(
            tasks
                .iter()
                .map(|task| task.content.as_str())
                .collect::<Vec<_>>(),
            ["Second", "First"]
        );
        assert!(matches!(
            store.outbox().unwrap().last().unwrap().operation,
            Operation::OrderResources { ref plans }
                if plans[0].positions.iter().map(|task| task.id.as_str()).collect::<Vec<_>>()
                    == [second_id.as_str(), first_id.as_str()]
        ));
    }

    #[test]
    fn tasks_can_be_added_at_the_top_or_bottom_of_manual_order() {
        let store = store();
        let inbox = store
            .projects()
            .unwrap()
            .into_iter()
            .find(|project| project.is_inbox)
            .unwrap();
        store.add_task("First", &inbox).unwrap();
        store.add_task("Bottom", &inbox).unwrap();
        let top_id = store.add_task_at_top("Top", &inbox).unwrap();
        let bottom_id = store.add_task_at_bottom("Last", &inbox).unwrap();

        let tasks = store.tasks_for(&NavId::Project(inbox.id)).unwrap();
        assert_eq!(
            tasks
                .iter()
                .map(|task| task.content.as_str())
                .collect::<Vec<_>>(),
            ["Top", "First", "Bottom", "Last"]
        );
        assert!(store.outbox().unwrap().iter().any(|entry| matches!(
            &entry.operation,
            Operation::QuickAdd {
                target_order: Some(0),
                ..
            } if entry.entity_id == top_id
        )));
        assert!(store.outbox().unwrap().iter().any(|entry| matches!(
            &entry.operation,
            Operation::QuickAdd {
                target_order: Some(3),
                ..
            } if entry.entity_id == bottom_id
        )));
    }

    #[test]
    fn override_survives_remote_project_merge() {
        let store = store();
        store
            .merge_remote(
                &[RemoteProject {
                    id: "p".into(),
                    name: "P".into(),
                    parent_id: None,
                    child_order: 1,
                    workspace_id: None,
                    is_inbox_project: false,
                    shared: false,
                    can_assign_tasks: false,
                    is_deleted: false,
                    is_archived: false,
                }],
                &[],
                &[],
                &[],
            )
            .unwrap();
        store.toggle_space("p", 7).unwrap();
        store
            .merge_remote(
                &[RemoteProject {
                    id: "p".into(),
                    name: "P2".into(),
                    parent_id: None,
                    child_order: 2,
                    workspace_id: None,
                    is_inbox_project: false,
                    shared: false,
                    can_assign_tasks: false,
                    is_deleted: false,
                    is_archived: false,
                }],
                &[],
                &[],
                &[],
            )
            .unwrap();
        assert_eq!(store.project("p").unwrap().unwrap().space(), 7);
        assert_eq!(store.toggle_space("p", 7).unwrap(), (1, true));
        assert_eq!(store.project("p").unwrap().unwrap().space_override, None);
    }

    #[test]
    fn hidden_project_membership_persists_and_controls_navigation() {
        let store = store();
        let project = RemoteProject {
            id: "later".into(),
            name: "Later".into(),
            parent_id: None,
            child_order: 1,
            workspace_id: None,
            is_inbox_project: false,
            shared: false,
            can_assign_tasks: false,
            is_deleted: false,
            is_archived: false,
        };
        store
            .merge_remote(std::slice::from_ref(&project), &[], &[], &[])
            .unwrap();
        assert!(store.toggle_project_hidden("later").unwrap());
        store.merge_remote(&[project], &[], &[], &[]).unwrap();
        assert!(store.project("later").unwrap().unwrap().is_hidden);

        let collapsed = store.nav_rows(false).unwrap();
        assert!(
            !collapsed
                .iter()
                .any(|row| matches!(row, NavRow::Item { name, .. } if name == "Later"))
        );
        let expanded = store.nav_rows(true).unwrap();
        assert!(
            expanded
                .iter()
                .any(|row| matches!(row, NavRow::Item { name, .. } if name == "Later"))
        );

        assert!(!store.toggle_project_hidden("later").unwrap());
        assert!(!store.project("later").unwrap().unwrap().is_hidden);
    }

    #[test]
    fn project_reordering_preserves_hidden_and_other_group_positions() {
        let store = store();
        let make_project = |id: &str, name: &str, child_order| RemoteProject {
            id: id.into(),
            name: name.into(),
            parent_id: None,
            child_order,
            workspace_id: None,
            is_inbox_project: false,
            shared: false,
            can_assign_tasks: false,
            is_deleted: false,
            is_archived: false,
        };
        let remote = vec![
            make_project("a", "A", 1),
            make_project("hidden", "Hidden", 2),
            make_project("b", "B", 3),
            make_project("other", "Other group", 4),
        ];
        store.merge_remote(&remote, &[], &[], &[]).unwrap();
        assert!(store.toggle_project_hidden("hidden").unwrap());
        assert_eq!(store.toggle_space("other", 2).unwrap(), (2, false));

        assert!(store.move_project("a", true).unwrap());
        let ordered = store
            .projects()
            .unwrap()
            .into_iter()
            .filter(|project| !project.is_inbox)
            .map(|project| (project.id, project.child_order))
            .collect::<Vec<_>>();
        assert_eq!(
            ordered,
            [("b", 0), ("hidden", 1), ("a", 2), ("other", 3)]
                .map(|(id, order)| (id.to_owned(), order))
        );

        let outbox = store.outbox().unwrap();
        assert_eq!(outbox.len(), 1);
        assert!(matches!(
            &outbox[0].operation,
            Operation::OrderResources { plans }
                if plans[0].positions.iter().map(|project| project.id.as_str()).collect::<Vec<_>>()
                    == ["b", "hidden", "a", "other"]
        ));

        // A stale pull cannot overwrite any part of an order waiting to sync.
        store.merge_remote(&remote, &[], &[], &[]).unwrap();
        let retained = store
            .projects()
            .unwrap()
            .into_iter()
            .filter(|project| !project.is_inbox)
            .map(|project| project.id)
            .collect::<Vec<_>>();
        assert_eq!(retained, ["b", "hidden", "a", "other"]);
        assert!(!store.move_project("a", true).unwrap());
    }

    #[test]
    fn inbox_views_and_filters_can_share_the_persistent_hidden_group() {
        let dir = tempdir().unwrap().keep();
        let path = dir.join("hidden-navigation.db");
        let store = Store::open(&path).unwrap();
        let inbox_id = store
            .projects()
            .unwrap()
            .into_iter()
            .find(|project| project.is_inbox)
            .unwrap()
            .id;
        store
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO filters(id,name,query,is_favorite) VALUES('filter','Favorite','p1',1)",
                [],
            )
            .unwrap();

        assert!(
            store
                .toggle_navigation_hidden(&NavId::Project(inbox_id.clone()))
                .unwrap()
        );
        assert!(store.toggle_navigation_hidden(&NavId::Today).unwrap());
        assert!(store.toggle_navigation_hidden(&NavId::Upcoming).unwrap());
        assert!(
            store
                .toggle_navigation_hidden(&NavId::Filter("filter".into()))
                .unwrap()
        );
        assert!(store.nav_rows(false).unwrap().is_empty());

        drop(store);
        let reopened = Store::open(path).unwrap();
        let names = reopened
            .nav_rows(true)
            .unwrap()
            .into_iter()
            .filter_map(|row| match row {
                NavRow::Item { name, .. } => Some(name),
                NavRow::Separator => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(names, ["Inbox", "Today", "Upcoming", "Favorite"]);

        assert!(!reopened.toggle_navigation_hidden(&NavId::Today).unwrap());
        assert!(matches!(
            reopened.nav_rows(false).unwrap().as_slice(),
            [NavRow::Item {
                id: NavId::Today,
                ..
            }]
        ));
    }

    #[test]
    fn navigation_orders_non_empty_spaces_numerically() {
        let store = store();
        let projects = [
            RemoteProject {
                id: "personal".into(),
                name: "Personal".into(),
                parent_id: None,
                child_order: 1,
                workspace_id: None,
                is_inbox_project: false,
                shared: false,
                can_assign_tasks: false,
                is_deleted: false,
                is_archived: false,
            },
            RemoteProject {
                id: "team".into(),
                name: "Team".into(),
                parent_id: None,
                child_order: 2,
                workspace_id: Some("workspace".into()),
                is_inbox_project: false,
                shared: true,
                can_assign_tasks: true,
                is_deleted: false,
                is_archived: false,
            },
            RemoteProject {
                id: "zero".into(),
                name: "Zero".into(),
                parent_id: None,
                child_order: 3,
                workspace_id: None,
                is_inbox_project: false,
                shared: false,
                can_assign_tasks: false,
                is_deleted: false,
                is_archived: false,
            },
            RemoteProject {
                id: "nine".into(),
                name: "Nine".into(),
                parent_id: None,
                child_order: 4,
                workspace_id: None,
                is_inbox_project: false,
                shared: false,
                can_assign_tasks: false,
                is_deleted: false,
                is_archived: false,
            },
        ];
        store.merge_remote(&projects, &[], &[], &[]).unwrap();
        store.toggle_space("zero", 0).unwrap();
        store.toggle_space("nine", 9).unwrap();

        let names = store
            .nav_rows(false)
            .unwrap()
            .into_iter()
            .filter_map(|row| match row {
                NavRow::Item { name, .. } => Some(name),
                NavRow::Separator => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "Inbox", "Today", "Upcoming", "Zero", "Personal", "Team", "Nine"
            ]
        );
    }

    #[test]
    fn navigation_keeps_child_projects_directly_below_their_parent() {
        let store = store();
        let project = |id: &str, name: &str, parent_id: Option<&str>, child_order| RemoteProject {
            id: id.into(),
            name: name.into(),
            parent_id: parent_id.map(str::to_owned),
            child_order,
            workspace_id: None,
            is_inbox_project: false,
            shared: false,
            can_assign_tasks: false,
            is_deleted: false,
            is_archived: false,
        };
        store
            .merge_remote(
                &[
                    project("parent", "Parent", None, 1),
                    project("other", "Other", None, 2),
                    project("child", "Child", Some("parent"), 99),
                ],
                &[],
                &[],
                &[],
            )
            .unwrap();

        let projects = store
            .nav_rows(false)
            .unwrap()
            .into_iter()
            .filter_map(|row| match row {
                NavRow::Item {
                    id: NavId::Project(_),
                    name,
                    depth,
                    is_inbox: false,
                    ..
                } => Some((name, depth)),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            projects,
            [
                ("Parent".into(), 0),
                ("Child".into(), 1),
                ("Other".into(), 0)
            ]
        );
    }

    fn navigation_group_names(rows: &[NavRow]) -> Vec<Vec<&str>> {
        let mut groups = vec![Vec::new()];
        for row in rows {
            match row {
                NavRow::Item { name, .. } => groups.last_mut().unwrap().push(name.as_str()),
                NavRow::Separator => groups.push(Vec::new()),
            }
        }
        groups.retain(|group| !group.is_empty());
        groups
    }

    #[test]
    fn visible_descendants_keep_a_hidden_roots_space_across_refresh_and_restart() {
        let store = store();
        let root = remote_project("root", "Root");
        let mut middle = remote_project("middle", "Hidden middle");
        middle.parent_id = Some("root".into());
        let mut child = remote_project("child", "Visible child");
        child.parent_id = Some("middle".into());
        let mut grandchild = remote_project("grandchild", "Grandchild");
        grandchild.parent_id = Some("child".into());
        grandchild.child_order = 0;
        let mut peer = remote_project("peer", "Peer");
        peer.parent_id = Some("middle".into());
        peer.child_order = 2;
        let mut personal = remote_project("personal", "Personal");
        personal.child_order = 10;
        let mut team = remote_project("team", "Team");
        team.workspace_id = Some("workspace".into());
        team.child_order = 20;
        let mut seven = remote_project("seven", "Space seven");
        seven.child_order = 30;
        let remote = vec![root, middle, child, grandchild, peer, personal, team, seven];
        store.merge_remote(&remote, &[], &[], &[]).unwrap();
        for (id, space) in [("root", 7), ("seven", 7), ("child", 2), ("peer", 9)] {
            store.toggle_space(id, space).unwrap();
        }
        store.toggle_project_hidden("root").unwrap();
        store.toggle_project_hidden("middle").unwrap();
        let expected = vec![
            vec!["Inbox", "Today", "Upcoming"],
            vec!["Personal"],
            vec!["Team"],
            vec!["Visible child", "Grandchild", "Peer", "Space seven"],
        ];
        assert_eq!(
            navigation_group_names(&store.nav_rows(false).unwrap()),
            expected
        );
        store.merge_remote(&remote, &[], &[], &[]).unwrap();
        let reopened = Store::open(store.path.clone()).unwrap();
        let collapsed = reopened.nav_rows(false).unwrap();
        assert_eq!(navigation_group_names(&collapsed), expected);
        assert!(
            collapsed.iter().any(
                |row| matches!(row, NavRow::Item { name, depth: 1, .. } if name == "Grandchild")
            )
        );
        let expanded = reopened.nav_rows(true).unwrap();
        let mut expected_expanded = expected;
        expected_expanded.push(vec!["Root", "Hidden middle"]);
        assert_eq!(navigation_group_names(&expanded), expected_expanded);
        let names = expanded
            .iter()
            .filter_map(|row| match row {
                NavRow::Item { name, .. } => Some(name),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(names.iter().collect::<HashSet<_>>().len(), names.len());
    }

    #[test]
    fn hidden_root_metadata_controls_child_default_space() {
        let store = store();
        let mut root = remote_project("root", "Root");
        root.workspace_id = Some("workspace".into());
        let mut child = remote_project("child", "Child");
        child.parent_id = Some("root".into());
        let personal = remote_project("personal", "Personal");
        let mut team = remote_project("team", "Team");
        team.shared = true;
        let mut remote = vec![root, child, personal, team];
        store.merge_remote(&remote, &[], &[], &[]).unwrap();
        store.toggle_project_hidden("root").unwrap();
        assert_eq!(
            navigation_group_names(&store.nav_rows(false).unwrap()),
            vec![
                vec!["Inbox", "Today", "Upcoming"],
                vec!["Personal"],
                vec!["Child", "Team"],
            ]
        );
        // A remote change to the hidden root's default grouping still applies.
        remote[0].workspace_id = None;
        remote[1].shared = true;
        store.merge_remote(&remote, &[], &[], &[]).unwrap();
        assert_eq!(
            navigation_group_names(&store.nav_rows(false).unwrap()),
            vec![
                vec!["Inbox", "Today", "Upcoming"],
                vec!["Child", "Personal"],
                vec!["Team"],
            ]
        );
    }

    #[test]
    fn sibling_reordering_uses_inherited_spaces_and_preserves_hidden_siblings() {
        let store = store();
        let root = remote_project("root", "Root");
        let mut a = remote_project("a", "A");
        a.parent_id = Some("root".into());
        let mut hidden = remote_project("hidden", "Hidden");
        hidden.parent_id = Some("root".into());
        hidden.child_order = 2;
        let mut b = remote_project("b", "B");
        b.parent_id = Some("root".into());
        b.child_order = 3;
        store
            .merge_remote(&[root, a, hidden, b], &[], &[], &[])
            .unwrap();
        for (id, space) in [("root", 7), ("a", 1), ("b", 9)] {
            store.toggle_space(id, space).unwrap();
        }
        store.toggle_project_hidden("root").unwrap();
        store.toggle_project_hidden("hidden").unwrap();

        assert!(store.move_project("a", true).unwrap());
        assert!(!store.move_project("a", true).unwrap());
        let siblings = store
            .projects()
            .unwrap()
            .into_iter()
            .filter(|project| project.parent_id.as_deref() == Some("root"))
            .map(|project| (project.id, project.child_order))
            .collect::<Vec<_>>();
        assert_eq!(
            siblings,
            [("b".into(), 0), ("hidden".into(), 1), ("a".into(), 2)]
        );
        assert_eq!(
            navigation_group_names(&store.nav_rows(false).unwrap()),
            vec![vec!["Inbox", "Today", "Upcoming"], vec!["B", "A"]]
        );
        assert!(store.move_project("a", false).unwrap());
        assert_eq!(store.outbox().unwrap().len(), 1);
        assert!(
            matches!(&store.outbox().unwrap()[0].operation, Operation::OrderResources { plans }
            if plans[0].positions.iter().map(|project| project.id.as_str()).collect::<Vec<_>>() == ["a", "hidden", "b"])
        );
    }

    #[test]
    fn cyclic_and_missing_project_ancestors_have_stable_spaces_without_duplicates() {
        let store = store();
        let mut a = remote_project("a", "A");
        a.parent_id = Some("b".into());
        let mut b = remote_project("b", "B");
        b.parent_id = Some("a".into());
        let mut child = remote_project("child", "Child");
        child.parent_id = Some("a".into());
        child.child_order = 2;
        let mut orphan = remote_project("orphan", "Orphan");
        orphan.parent_id = Some("missing".into());
        let mut self_parent = remote_project("self", "Self");
        self_parent.parent_id = Some("self".into());
        store
            .merge_remote(&[a, b, child, orphan, self_parent], &[], &[], &[])
            .unwrap();
        for (id, space) in [("a", 7), ("b", 2), ("child", 4), ("orphan", 3), ("self", 5)] {
            store.toggle_space(id, space).unwrap();
        }
        store.toggle_project_hidden("a").unwrap();
        for down in [true, false] {
            let projects = store.projects().unwrap();
            let spaces = project_display_spaces(&projects);
            for id in ["a", "b", "child"] {
                assert_eq!(spaces[id], 7);
            }
            assert_eq!(spaces["orphan"], 3);
            assert_eq!(spaces["self"], 5);
            for show_hidden in [false, true] {
                let rows = store.nav_rows(show_hidden).unwrap();
                let ids = rows
                    .iter()
                    .filter_map(|row| match row {
                        NavRow::Item {
                            id: NavId::Project(id),
                            is_inbox: false,
                            ..
                        } => Some(id.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(ids.len(), if show_hidden { 5 } else { 4 });
                assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len());
            }
            assert!(store.move_project("b", down).unwrap());
        }
    }

    #[test]
    fn task_parent_relationship_survives_remote_cache_round_trip() {
        let store = store();
        let remote = RemoteTask {
            id: "child".into(),
            project_id: "inbox".into(),
            parent_id: Some("parent".into()),
            responsible_uid: None,
            content: "Child".into(),
            description: String::new(),
            labels: vec![],
            due: None,
            priority: 1,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: None,
            is_deleted: false,
        };

        store.merge_remote(&[], &[remote], &[], &[]).unwrap();

        assert_eq!(
            store.task("child").unwrap().unwrap().parent_id.as_deref(),
            Some("parent")
        );
    }

    #[test]
    fn collaborator_names_are_cached_and_refreshed_for_assigned_tasks() {
        let store = store();
        store
            .merge_collaborators(&[RemoteCollaborator {
                id: "person-1".into(),
                full_name: "Ada Lovelace".into(),
            }])
            .unwrap();
        let remote = RemoteTask {
            id: "assigned".into(),
            project_id: "inbox".into(),
            parent_id: None,
            responsible_uid: Some("person-1".into()),
            content: "Review".into(),
            description: String::new(),
            labels: vec![],
            due: None,
            priority: 1,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: None,
            is_deleted: false,
        };
        store.merge_remote(&[], &[remote], &[], &[]).unwrap();
        assert_eq!(
            store.task("assigned").unwrap().unwrap().assignee.as_deref(),
            Some("Ada Lovelace")
        );

        store
            .merge_collaborators(&[RemoteCollaborator {
                id: "person-1".into(),
                full_name: "Ada Byron".into(),
            }])
            .unwrap();
        assert_eq!(
            store.task("assigned").unwrap().unwrap().assignee.as_deref(),
            Some("Ada Byron")
        );
    }

    #[test]
    fn canonical_remote_inbox_absorbs_local_inbox() {
        let store = store();
        let local = store.projects().unwrap().remove(0);
        store.add_task("offline", &local).unwrap();
        store
            .toggle_navigation_hidden(&NavId::Project(local.id.clone()))
            .unwrap();
        store
            .merge_remote(
                &[RemoteProject {
                    id: "remote-inbox".into(),
                    name: "Inbox".into(),
                    parent_id: None,
                    child_order: 0,
                    workspace_id: None,
                    is_inbox_project: true,
                    shared: false,
                    can_assign_tasks: false,
                    is_deleted: false,
                    is_archived: false,
                }],
                &[],
                &[],
                &[],
            )
            .unwrap();
        let projects = store.projects().unwrap();
        assert_eq!(projects.iter().filter(|p| p.is_inbox).count(), 1);
        assert_eq!(
            projects.iter().find(|p| p.is_inbox).unwrap().id,
            "remote-inbox"
        );
        assert!(projects.iter().find(|p| p.is_inbox).unwrap().is_hidden);
        assert_eq!(
            store
                .tasks_for(&NavId::Project("remote-inbox".into()))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn pending_local_task_is_not_overwritten_by_pull() {
        let store = store();
        let remote = RemoteTask {
            id: "t".into(),
            project_id: "inbox".into(),
            parent_id: None,
            responsible_uid: None,
            content: "Remote".into(),
            description: String::new(),
            labels: vec![],
            due: None,
            priority: 1,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: None,
            is_deleted: false,
        };
        store
            .merge_remote(&[], std::slice::from_ref(&remote), &[], &[])
            .unwrap();
        store.edit_task("t", "Local", "").unwrap();
        store.merge_remote(&[], &[remote], &[], &[]).unwrap();
        assert_eq!(
            store.tasks_for(&NavId::Project("inbox".into())).unwrap()[0].content,
            "Local"
        );
    }

    #[test]
    fn completed_history_response_is_stored_as_completed() {
        let store = store();
        let remote = RemoteTask {
            id: "completed-task".into(),
            project_id: "inbox".into(),
            parent_id: None,
            responsible_uid: None,
            content: "Already done".into(),
            description: String::new(),
            labels: vec![],
            due: None,
            priority: 1,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: Some("2026-10-12T10:00:00Z".into()),
            is_deleted: false,
        };

        store.merge_completed_tasks(&[remote]).unwrap();
        assert!(
            store
                .tasks_for(&NavId::Project("inbox".into()))
                .unwrap()
                .is_empty()
        );
        let tasks = store
            .tasks_for_view(&NavId::Project("inbox".into()), true)
            .unwrap();
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].checked);
    }

    #[test]
    fn completed_history_does_not_hide_an_active_recurring_task() {
        let store = store();
        let mut task = RemoteTask {
            id: "recurring-task".into(),
            project_id: "inbox".into(),
            parent_id: None,
            responsible_uid: None,
            content: "Daily task".into(),
            description: String::new(),
            labels: vec![],
            due: None,
            priority: 1,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: None,
            is_deleted: false,
        };
        store
            .merge_remote(&[], std::slice::from_ref(&task), &[], &[])
            .unwrap();
        task.completed_at = Some("2026-10-12T10:00:00Z".into());
        store.merge_completed_tasks(&[task]).unwrap();

        let tasks = store.tasks_for(&NavId::Project("inbox".into())).unwrap();
        assert_eq!(tasks.len(), 1);
        assert!(!tasks[0].checked);
    }

    #[test]
    fn label_picker_source_includes_personal_and_shared_task_labels() {
        let store = store();
        let task = RemoteTask {
            id: "t".into(),
            project_id: "inbox".into(),
            parent_id: None,
            responsible_uid: None,
            content: "Task".into(),
            description: String::new(),
            labels: vec!["Shared".into(), "personal".into()],
            due: None,
            priority: 1,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: None,
            is_deleted: false,
        };
        let personal = RemoteLabel {
            id: "label-1".into(),
            name: "Personal".into(),
            item_order: 0,
            is_deleted: false,
        };
        store.merge_remote(&[], &[task], &[personal], &[]).unwrap();

        assert_eq!(store.labels().unwrap(), ["Personal", "Shared"]);
    }

    #[test]
    fn temporary_task_id_mapping_is_durable() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let local_id = store.add_task("Milk", &inbox).unwrap();
        store.edit_task(&local_id, "Oat milk", "").unwrap();
        let remote = RemoteTask {
            id: "remote-task".into(),
            project_id: inbox.id,
            parent_id: None,
            responsible_uid: None,
            content: "Milk".into(),
            description: String::new(),
            labels: vec![],
            due: None,
            priority: 1,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: None,
            is_deleted: false,
        };
        store.replace_task_id(&local_id, &remote).unwrap();
        assert_eq!(
            store.resolve_task_id(&local_id).unwrap().as_deref(),
            Some("remote-task")
        );
        assert!(
            store
                .outbox()
                .unwrap()
                .iter()
                .all(|entry| entry.entity_id == "remote-task")
        );
    }

    #[test]
    fn task_mutations_resolve_obsolete_temporary_ids() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let local_id = store.add_task("Milk", &inbox).unwrap();
        let add_seq = store.outbox().unwrap()[0].seq;
        let remote = RemoteTask {
            id: "remote-task".into(),
            project_id: inbox.id,
            parent_id: None,
            responsible_uid: None,
            content: "Milk".into(),
            description: String::new(),
            labels: vec![],
            due: None,
            priority: 1,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: None,
            is_deleted: false,
        };
        store.replace_task_id(&local_id, &remote).unwrap();
        store.finish_outbox(add_seq).unwrap();

        store
            .edit_task(&local_id, "Oat milk", "Two bottles")
            .unwrap();

        let task = store.task("remote-task").unwrap().unwrap();
        assert_eq!(task.content, "Oat milk");
        assert_eq!(task.description, "Two bottles");
        assert_eq!(store.outbox().unwrap()[0].entity_id, "remote-task");
    }

    #[test]
    fn startup_repairs_queued_operations_with_obsolete_task_ids() {
        let store = store();
        let path = store.path.clone();
        let inbox = store.projects().unwrap().remove(0);
        let local_id = store.add_task("Milk", &inbox).unwrap();
        let remote = RemoteTask {
            id: "remote-task".into(),
            project_id: inbox.id,
            parent_id: None,
            responsible_uid: None,
            content: "Milk".into(),
            description: String::new(),
            labels: vec![],
            due: None,
            priority: 1,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: None,
            is_deleted: false,
        };
        store.replace_task_id(&local_id, &remote).unwrap();
        store
            .connect()
            .unwrap()
            .execute(
                "UPDATE outbox SET entity_id=?1 WHERE entity_id='remote-task'",
                [&local_id],
            )
            .unwrap();
        drop(store);

        let reopened = Store::open(path).unwrap();
        assert!(
            reopened
                .outbox()
                .unwrap()
                .iter()
                .all(|entry| entry.entity_id == "remote-task")
        );
    }

    #[test]
    fn replacing_a_local_parent_id_updates_cached_children() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let parent_id = store.add_task("Parent", &inbox).unwrap();
        let child_id = store.add_child_task("Child", &inbox, &parent_id).unwrap();
        let remote = RemoteTask {
            id: "remote-parent".into(),
            project_id: inbox.id,
            parent_id: None,
            responsible_uid: None,
            content: "Parent".into(),
            description: String::new(),
            labels: vec![],
            due: None,
            priority: 1,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: None,
            is_deleted: false,
        };

        store.replace_task_id(&parent_id, &remote).unwrap();

        assert_eq!(
            store.task(&child_id).unwrap().unwrap().parent_id.as_deref(),
            Some("remote-parent")
        );
    }

    #[test]
    fn id_mapping_does_not_resurrect_an_undone_addition() {
        let store = store();
        let inbox = store.projects().unwrap().remove(0);
        let local_id = store.add_task("Temporary", &inbox).unwrap();
        store.delete_task(&local_id).unwrap();
        let remote = RemoteTask {
            id: "remote-deleted-task".into(),
            project_id: inbox.id,
            parent_id: None,
            responsible_uid: None,
            content: "Temporary".into(),
            description: String::new(),
            labels: vec![],
            due: None,
            priority: 1,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: None,
            is_deleted: false,
        };

        store.replace_task_id(&local_id, &remote).unwrap();
        assert!(
            store
                .tasks_for_view(&NavId::Project(remote.project_id), true)
                .unwrap()
                .is_empty()
        );
        assert!(store.outbox().unwrap().iter().any(|entry| {
            entry.entity_id == "remote-deleted-task"
                && matches!(entry.operation, Operation::DeleteTask)
        }));
    }

    #[test]
    fn undo_recreates_a_deleted_task_tree_after_delete_already_synced() {
        let store = store();
        let task = |id: &str, parent_id: Option<&str>, content: &str| RemoteTask {
            id: id.into(),
            project_id: "inbox".into(),
            parent_id: parent_id.map(str::to_owned),
            responsible_uid: None,
            content: content.into(),
            description: format!("{content} description"),
            labels: vec!["Test".into()],
            due: Some(Due {
                string: Some("tomorrow".into()),
                ..Due::default()
            }),
            priority: 4,
            child_order: 0,
            checked: false,
            is_completed: false,
            completed_at: None,
            is_deleted: false,
        };
        store
            .merge_remote(
                &[],
                &[
                    task("parent", None, "Parent"),
                    task("child", Some("parent"), "Child"),
                ],
                &[],
                &[],
            )
            .unwrap();
        let deleted = store.delete_task_tree("parent").unwrap();
        let delete_seq = store
            .outbox()
            .unwrap()
            .into_iter()
            .find(|entry| matches!(entry.operation, Operation::DeleteTask))
            .unwrap()
            .seq;
        store.finish_outbox(delete_seq).unwrap();

        let restored = store.restore_deleted_tasks(&deleted).unwrap();

        assert_eq!(restored.len(), 2);
        assert!(restored.iter().all(|task| task.id.starts_with("local:")));
        assert_eq!(
            restored[1].parent_id.as_deref(),
            Some(restored[0].id.as_str())
        );
        let outbox = store.outbox().unwrap();
        assert_eq!(
            outbox
                .iter()
                .filter(|entry| matches!(entry.operation, Operation::QuickAdd { .. }))
                .count(),
            2
        );
        assert!(
            !outbox
                .iter()
                .any(|entry| matches!(entry.operation, Operation::DeleteTask))
        );
    }
}
