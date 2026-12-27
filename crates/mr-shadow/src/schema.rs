//! Schema snapshots from `information_schema`, and their differences.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::client::Client;
use crate::tsv::{Row, opt, text};
use crate::{Result, quote_str};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schema {
    /// Keyed by `database.table`.
    pub tables: BTreeMap<String, Table>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table {
    /// `BASE TABLE` or `VIEW`.
    pub kind: String,
    pub engine: Option<String>,
    pub collation: Option<String>,
    /// In ordinal order.
    pub columns: Vec<Column>,
    pub indexes: BTreeMap<String, Index>,
    pub foreign_keys: BTreeMap<String, ForeignKey>,
    pub triggers: BTreeMap<String, Trigger>,
    pub view_definition: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub column_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub extra: String,
    pub collation: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub unique: bool,
    pub index_type: String,
    /// `name` or `name(prefix)`; `(expression)` for functional parts.
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKey {
    pub columns: Vec<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_update: String,
    pub on_delete: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trigger {
    pub timing: String,
    pub event: String,
    pub statement: String,
}

impl Schema {
    /// The queries [`Schema::from_sections`] reads, in order.
    pub fn queries(databases: &[String]) -> Vec<String> {
        let dbs = if databases.is_empty() {
            "NULL".to_owned()
        } else {
            databases.iter().map(|d| quote_str(d)).collect::<Vec<_>>().join(", ")
        };
        vec![
            format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE, ENGINE, TABLE_COLLATION FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA IN ({dbs})"
            ),
            format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA, COLLATION_NAME \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA IN ({dbs}) ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION"
            ),
            format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, INDEX_NAME, NON_UNIQUE, COLUMN_NAME, SUB_PART, INDEX_TYPE \
             FROM information_schema.STATISTICS WHERE TABLE_SCHEMA IN ({dbs}) \
             ORDER BY TABLE_SCHEMA, TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX"
            ),
            format!(
                "SELECT k.TABLE_SCHEMA, k.TABLE_NAME, k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA, \
             k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME, r.UPDATE_RULE, r.DELETE_RULE \
             FROM information_schema.KEY_COLUMN_USAGE k JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
             ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME \
             WHERE k.TABLE_SCHEMA IN ({dbs}) AND k.REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY k.TABLE_SCHEMA, k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION"
            ),
            format!(
                "SELECT TRIGGER_SCHEMA, EVENT_OBJECT_TABLE, TRIGGER_NAME, ACTION_TIMING, EVENT_MANIPULATION, ACTION_STATEMENT \
             FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA IN ({dbs})"
            ),
            format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, VIEW_DEFINITION FROM information_schema.VIEWS WHERE TABLE_SCHEMA IN ({dbs})"
            ),
        ]
    }

    /// Read the schema of `databases` (one client session).
    pub fn read(client: &Client, databases: &[String]) -> Result<Schema> {
        let sections = client.query_sections(&Schema::queries(databases))?;
        Ok(Schema::from_sections(&sections))
    }

    /// Build a schema from the results of [`Schema::queries`].
    pub fn from_sections(sections: &[Vec<Row>]) -> Schema {
        let mut schema = Schema::default();
        let empty = Vec::new();
        let section = |i: usize| sections.get(i).unwrap_or(&empty);
        let key = |r: &Row| format!("{}.{}", text(r, 0), text(r, 1));
        for r in section(0) {
            schema.tables.insert(
                key(r),
                Table { kind: text(r, 2), engine: opt(r, 3), collation: opt(r, 4), ..Default::default() },
            );
        }
        for r in section(1) {
            if let Some(t) = schema.tables.get_mut(&key(r)) {
                t.columns.push(Column {
                    name: text(r, 2),
                    column_type: text(r, 3),
                    nullable: text(r, 4) == "YES",
                    default: opt(r, 5),
                    extra: text(r, 6),
                    collation: opt(r, 7),
                });
            }
        }
        for r in section(2) {
            if let Some(t) = schema.tables.get_mut(&key(r)) {
                let idx = t.indexes.entry(text(r, 2)).or_insert_with(|| Index {
                    unique: text(r, 3) == "0",
                    index_type: text(r, 6),
                    columns: Vec::new(),
                });
                let col = opt(r, 4).unwrap_or_else(|| "(expression)".into());
                idx.columns.push(match opt(r, 5) {
                    Some(len) => format!("{col}({len})"),
                    None => col,
                });
            }
        }
        for r in section(3) {
            if let Some(t) = schema.tables.get_mut(&key(r)) {
                let fk = t.foreign_keys.entry(text(r, 2)).or_insert_with(|| ForeignKey {
                    ref_table: format!("{}.{}", text(r, 4), text(r, 5)),
                    on_update: text(r, 7),
                    on_delete: text(r, 8),
                    ..Default::default()
                });
                fk.columns.push(text(r, 3));
                fk.ref_columns.push(text(r, 6));
            }
        }
        for r in section(4) {
            if let Some(t) = schema.tables.get_mut(&key(r)) {
                t.triggers.insert(text(r, 2), Trigger { timing: text(r, 3), event: text(r, 4), statement: text(r, 5) });
            }
        }
        for r in section(5) {
            if let Some(t) = schema.tables.get_mut(&key(r)) {
                t.view_definition = opt(r, 2);
            }
        }
        schema
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Removed,
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    Table,
    View,
    Column,
    Index,
    ForeignKey,
    Trigger,
}

impl ObjectKind {
    fn label(self) -> &'static str {
        match self {
            ObjectKind::Table => "table",
            ObjectKind::View => "view",
            ObjectKind::Column => "column",
            ObjectKind::Index => "index",
            ObjectKind::ForeignKey => "foreign key",
            ObjectKind::Trigger => "trigger",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaChange {
    pub kind: ChangeKind,
    pub object: ObjectKind,
    /// `db.table`, `db.table.column`, `db.table.index`, …
    pub name: String,
    pub detail: String,
}

impl fmt::Display for SchemaChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = match self.kind {
            ChangeKind::Added => '+',
            ChangeKind::Removed => '-',
            ChangeKind::Changed => '~',
        };
        write!(f, "{sign} {} {}", self.object.label(), self.name)?;
        if !self.detail.is_empty() {
            write!(f, "  {}", self.detail)?;
        }
        Ok(())
    }
}

fn column_def(c: &Column, with_collation: bool) -> String {
    let mut s = c.column_type.clone();
    if !c.nullable {
        s.push_str(" NOT NULL");
    }
    if let Some(d) = &c.default {
        s.push_str(" DEFAULT ");
        s.push_str(d);
    }
    if !c.extra.is_empty() {
        s.push(' ');
        s.push_str(&c.extra);
    }
    if with_collation && let Some(col) = &c.collation {
        s.push_str(" COLLATE ");
        s.push_str(col);
    }
    s
}

fn index_def(i: &Index) -> String {
    format!("{}({}) {}", if i.unique { "UNIQUE " } else { "" }, i.columns.join(", "), i.index_type)
}

fn fk_def(k: &ForeignKey) -> String {
    format!(
        "({}) → {}({}) ON UPDATE {} ON DELETE {}",
        k.columns.join(", "),
        k.ref_table,
        k.ref_columns.join(", "),
        k.on_update,
        k.on_delete
    )
}

fn trigger_def(t: &Trigger) -> String {
    format!("{} {}", t.timing, t.event)
}

/// Compare keyed maps, calling `describe` for one side and `changed` for both.
fn diff_map<T: PartialEq>(
    out: &mut Vec<SchemaChange>,
    object: ObjectKind,
    prefix: &str,
    before: &BTreeMap<String, T>,
    after: &BTreeMap<String, T>,
    describe: impl Fn(&T) -> String,
) {
    for (name, b) in before {
        let full = format!("{prefix}.{name}");
        match after.get(name) {
            None => out.push(SchemaChange { kind: ChangeKind::Removed, object, name: full, detail: describe(b) }),
            Some(a) if a != b => out.push(SchemaChange {
                kind: ChangeKind::Changed,
                object,
                name: full,
                detail: format!("{} → {}", describe(b), describe(a)),
            }),
            Some(_) => {}
        }
    }
    for (name, a) in after {
        if !before.contains_key(name) {
            out.push(SchemaChange {
                kind: ChangeKind::Added,
                object,
                name: format!("{prefix}.{name}"),
                detail: describe(a),
            });
        }
    }
}

/// What changed from `before` to `after`, tables in name order.
pub fn diff(before: &Schema, after: &Schema) -> Vec<SchemaChange> {
    let mut out = Vec::new();
    let object_of = |t: &Table| if t.kind == "VIEW" { ObjectKind::View } else { ObjectKind::Table };
    for (name, b) in &before.tables {
        let Some(a) = after.tables.get(name) else {
            out.push(SchemaChange {
                kind: ChangeKind::Removed,
                object: object_of(b),
                name: name.clone(),
                detail: format!("{} columns", b.columns.len()),
            });
            continue;
        };
        let mut table_detail = Vec::new();
        if a.engine != b.engine {
            table_detail.push(format!(
                "engine {} → {}",
                b.engine.as_deref().unwrap_or("-"),
                a.engine.as_deref().unwrap_or("-")
            ));
        }
        if a.collation != b.collation {
            table_detail.push(format!(
                "collation {} → {}",
                b.collation.as_deref().unwrap_or("-"),
                a.collation.as_deref().unwrap_or("-")
            ));
        }
        if a.view_definition != b.view_definition {
            table_detail.push("definition changed".into());
        }
        if a.kind != b.kind {
            table_detail.push(format!("{} → {}", b.kind, a.kind));
        }
        if !table_detail.is_empty() {
            out.push(SchemaChange {
                kind: ChangeKind::Changed,
                object: object_of(a),
                name: name.clone(),
                detail: table_detail.join(", "),
            });
        }

        let bc: BTreeMap<String, &Column> = b.columns.iter().map(|c| (c.name.clone(), c)).collect();
        let ac: BTreeMap<String, &Column> = a.columns.iter().map(|c| (c.name.clone(), c)).collect();
        // Columns in the table's own order: removed ones in old order, then current ones in new order.
        for c in &b.columns {
            if !ac.contains_key(&c.name) {
                out.push(SchemaChange {
                    kind: ChangeKind::Removed,
                    object: ObjectKind::Column,
                    name: format!("{name}.{}", c.name),
                    detail: column_def(c, false),
                });
            }
        }
        for c in &a.columns {
            match bc.get(&c.name) {
                None => out.push(SchemaChange {
                    kind: ChangeKind::Added,
                    object: ObjectKind::Column,
                    name: format!("{name}.{}", c.name),
                    detail: column_def(c, false),
                }),
                Some(old) if *old != c => {
                    let coll = old.collation != c.collation;
                    out.push(SchemaChange {
                        kind: ChangeKind::Changed,
                        object: ObjectKind::Column,
                        name: format!("{name}.{}", c.name),
                        detail: format!("{} → {}", column_def(old, coll), column_def(c, coll)),
                    });
                }
                Some(_) => {}
            }
        }
        diff_map(&mut out, ObjectKind::Index, name, &b.indexes, &a.indexes, index_def);
        diff_map(&mut out, ObjectKind::ForeignKey, name, &b.foreign_keys, &a.foreign_keys, fk_def);
        diff_map(&mut out, ObjectKind::Trigger, name, &b.triggers, &a.triggers, trigger_def);
    }
    for (name, a) in &after.tables {
        if !before.tables.contains_key(name) {
            out.push(SchemaChange {
                kind: ChangeKind::Added,
                object: object_of(a),
                name: name.clone(),
                detail: format!("{} columns", a.columns.len()),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str, nullable: bool) -> Column {
        Column { name: name.into(), column_type: ty.into(), nullable, ..Default::default() }
    }

    fn orders() -> Table {
        Table {
            kind: "BASE TABLE".into(),
            engine: Some("InnoDB".into()),
            columns: vec![
                col("id", "bigint unsigned", false),
                col("status", "varchar(20)", false),
                col("note", "text", true),
            ],
            indexes: [(
                "PRIMARY".to_owned(),
                Index { unique: true, index_type: "BTREE".into(), columns: vec!["id".into()] },
            )]
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn identical_schemas_have_no_changes() {
        let s = Schema { tables: [("shop.orders".to_owned(), orders())].into() };
        assert!(diff(&s, &s.clone()).is_empty());
    }

    #[test]
    fn reports_every_kind_of_change() {
        let before =
            Schema { tables: [("shop.orders".to_owned(), orders()), ("shop.old".to_owned(), orders())].into() };
        let mut o = orders();
        o.columns[1].column_type = "varchar(32)".into();
        o.columns[1].default = Some("new".into());
        o.columns.remove(2);
        o.columns.push(col("paid_at", "datetime", true));
        o.indexes.insert(
            "idx_status".into(),
            Index { unique: false, index_type: "BTREE".into(), columns: vec!["status".into(), "note(10)".into()] },
        );
        o.engine = Some("MyISAM".into());
        let after = Schema { tables: [("shop.orders".to_owned(), o), ("shop.events".to_owned(), orders())].into() };

        let changes: Vec<String> = diff(&before, &after).iter().map(ToString::to_string).collect();
        assert_eq!(
            changes,
            [
                "- table shop.old  3 columns",
                "~ table shop.orders  engine InnoDB → MyISAM",
                "- column shop.orders.note  text",
                "~ column shop.orders.status  varchar(20) NOT NULL → varchar(32) NOT NULL DEFAULT new",
                "+ column shop.orders.paid_at  datetime",
                "+ index shop.orders.idx_status  (status, note(10)) BTREE",
                "+ table shop.events  3 columns",
            ]
        );
    }
}
