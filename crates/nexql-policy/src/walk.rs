// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! One complete walk over a parsed statement.
//!
//! Every `pg_query` protobuf type derives [`serde::Serialize`], so a
//! [`Serializer`] is handed every field of every node, including types added
//! by a later `pg_query`. There is no list of node types to keep up to date.
//! Anything the walk does not understand is an error, and callers refuse the
//! statement.

use std::collections::{BTreeSet, HashMap};
use std::fmt;

use pg_query::protobuf;
use serde::ser::{self, Serialize, SerializeSeq, SerializeStruct, Serializer};

use crate::error::PolicyError;

/// Statement facts the policy checks need, collected from the whole tree.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SqlFacts {
    /// Every function call, wherever it is written.
    pub functions: Vec<FunctionRef>,
    /// Names written as a column of something: `x.name` or `(…).name`.
    /// PostgreSQL also accepts these as a call, `name(x)`.
    pub attributes: Vec<AttributeRef>,
    /// Every operator, by name. Each one calls a function.
    pub operators: BTreeSet<String>,
    /// Every type, by name. A cast can call a function.
    pub types: BTreeSet<String>,
    /// `FROM f(…)` appears somewhere, so an alias can stand for a plain value.
    pub from_function: bool,
    /// Every relation name, except `FOR UPDATE OF x`, where `x` can only name
    /// an item already in `FROM`.
    pub relations: Vec<RelationRef>,
    /// Names defined by `WITH`.
    pub cte_names: BTreeSet<String>,
    /// Struct name of each top-level statement, in order.
    pub roots: Vec<&'static str>,
    /// Struct name of every statement node at any depth, e.g. `SelectStmt`.
    pub statements: BTreeSet<&'static str>,
    /// A `SELECT … INTO` appears somewhere.
    pub select_into: bool,
    pub copies: Vec<CopyRef>,
    /// The number of every `$n`.
    pub parameters: BTreeSet<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FunctionRef {
    pub schema: Option<String>,
    pub name: String,
    pub arg_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttributeRef {
    pub name: String,
    /// Written after an expression, `(…).name`, not after a table name.
    pub of_expression: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelationRef {
    pub schema: Option<String>,
    pub name: String,
    /// The name refers to a `WITH` query that is in scope where it is written.
    pub is_cte: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CopyRef {
    pub is_program: bool,
    pub has_filename: bool,
}

/// Collect [`SqlFacts`] from `tree`, or refuse it.
pub(crate) fn facts(tree: &protobuf::ParseResult) -> Result<SqlFacts, PolicyError> {
    let mut walker = Walker::default();
    tree.serialize(&mut walker).map_err(|err| {
        PolicyError::SqlRejected(format!("statement could not be checked completely: {err}"))
    })?;
    Ok(walker.finish())
}

/// Places where PostgreSQL itself stores an empty node. Anywhere else an empty
/// node is one this build cannot read.
fn empty_node_is_normal(parent: &Frame, outer: &[Frame]) -> bool {
    match (parent.name, parent.field) {
        // Plain `DISTINCT`, without `ON (…)`.
        ("SelectStmt", "distinct_clause") => parent.seq_len == Some(1),
        // `aggregate(*)` signatures and `NONE` operator arguments.
        ("ObjectWithArgs", "objargs") | ("DefineStmt", "args") => true,
        ("List", "items") => match outer {
            [.., owner, node] if node.name == "Node" => match (owner.name, owner.field) {
                // The argument list of `CREATE AGGREGATE`.
                ("DefineStmt", "args") => true,
                // `FROM f(…)` is a pair: the call, then its column definitions.
                ("RangeFunction", "functions") => {
                    parent.seq_len == Some(2) && parent.seq_position == 2
                }
                _ => false,
            },
            _ => false,
        },
        _ => false,
    }
}

/// A struct being visited.
#[derive(Debug, Default)]
struct Frame {
    /// Increases in visiting order.
    id: u32,
    name: &'static str,
    field: &'static str,
    /// Length of the sequence in the current field.
    seq_len: Option<usize>,
    /// Which element of that sequence is being visited, from 1.
    seq_position: usize,
    schema: String,
    ident: String,
    parts: Vec<String>,
    arg_count: usize,
    has_star: bool,
    is_program: bool,
    has_filename: bool,
}

struct SeenRelation {
    schema: String,
    name: String,
    /// Ids of the enclosing structs when the name can refer to a CTE: written
    /// as a FROM item, not as the target of a command.
    scope: Option<Vec<u32>>,
}

struct SeenCte {
    id: u32,
    name: String,
    with: u32,
    /// The statement the `WITH` belongs to.
    owner: u32,
}

#[derive(Default)]
struct Walker {
    next_id: u32,
    stack: Vec<Frame>,
    facts: SqlFacts,
    relations: Vec<SeenRelation>,
    ctes: Vec<SeenCte>,
    recursive_withs: BTreeSet<u32>,
}

impl Walker {
    fn finish(mut self) -> SqlFacts {
        let mut by_name: HashMap<&str, Vec<&SeenCte>> = HashMap::new();
        for cte in &self.ctes {
            by_name.entry(&cte.name).or_default().push(cte);
        }
        for rel in &self.relations {
            let is_cte = rel.schema.is_empty()
                && rel.scope.as_ref().is_some_and(|scope| {
                    by_name
                        .get(rel.name.as_str())
                        .is_some_and(|ctes| ctes.iter().any(|cte| self.in_scope(cte, scope)))
                });
            self.facts.relations.push(RelationRef {
                schema: non_empty(&rel.schema),
                name: rel.name.clone(),
                is_cte,
            });
        }
        self.facts.cte_names = self.ctes.iter().map(|cte| cte.name.clone()).collect();
        self.facts
    }

    /// PostgreSQL's rule: a `WITH` query is visible in the statement that owns
    /// the `WITH`. Inside that `WITH` it is visible to later queries only,
    /// or to all of them with `RECURSIVE`.
    fn in_scope(&self, cte: &SeenCte, scope: &[u32]) -> bool {
        if !scope.contains(&cte.owner) {
            return false;
        }
        if !scope.contains(&cte.with) || self.recursive_withs.contains(&cte.with) {
            return true;
        }
        self.ctes
            .iter()
            .any(|other| other.with == cte.with && other.id > cte.id && scope.contains(&other.id))
    }

    fn top(&mut self) -> Result<&mut Frame, WalkError> {
        self.stack
            .last_mut()
            .ok_or_else(|| WalkError("value outside a node".into()))
    }

    /// The struct that holds the node wrapper around the current struct, when
    /// there is one: `FuncCall` for a name part in `FuncCall.funcname`.
    fn node_owner(&mut self) -> Option<&mut Frame> {
        match self.stack.as_mut_slice() {
            [.., owner, node] if node.name == "Node" => Some(owner),
            _ => None,
        }
    }

    fn push(&mut self, name: &'static str) -> Result<(), WalkError> {
        let mut is_root = false;
        if let Some(owner) = self.node_owner() {
            match (owner.name, owner.field) {
                ("RawStmt", "stmt") => is_root = true,
                ("FuncCall", "funcname") if name != "String" => {
                    return Err(WalkError(format!("unexpected {name} in a function name")));
                }
                ("FuncCall", "args") => owner.arg_count += 1,
                // `t.*` names no attribute.
                ("ColumnRef", "fields") if name == "AStar" => owner.has_star = true,
                _ => {}
            }
        }
        if is_root {
            self.facts.roots.push(name);
        }
        if name == "RangeFunction" {
            self.facts.from_function = true;
        }
        if name == "IntoClause"
            && let Some(parent) = self.stack.last()
            && parent.name == "SelectStmt"
        {
            self.facts.select_into = true;
        }
        if name.ends_with("Stmt") && name != "RawStmt" {
            self.facts.statements.insert(name);
        }
        self.next_id += 1;
        self.stack.push(Frame {
            id: self.next_id,
            name,
            ..Frame::default()
        });
        Ok(())
    }

    fn pop(&mut self) -> Result<(), WalkError> {
        let frame = self
            .stack
            .pop()
            .ok_or_else(|| WalkError("unbalanced node".into()))?;
        match frame.name {
            "String" => {
                let Some(owner) = self.node_owner() else {
                    return Ok(());
                };
                match (owner.name, owner.field) {
                    ("FuncCall", "funcname") if frame.ident.is_empty() => {
                        return Err(WalkError("function name is empty".into()));
                    }
                    ("FuncCall", "funcname") | ("ColumnRef", "fields") => {
                        owner.parts.push(frame.ident);
                    }
                    ("AExpr", "name") | ("SubLink", "oper_name") | ("SortBy", "use_op") => {
                        self.facts.operators.insert(frame.ident);
                    }
                    ("TypeName", "names") => {
                        self.facts.types.insert(frame.ident);
                    }
                    ("AIndirection", "indirection") => self.facts.attributes.push(AttributeRef {
                        name: frame.ident,
                        of_expression: true,
                    }),
                    _ => {}
                }
            }
            "ColumnRef" => {
                let mut parts = frame.parts;
                if !frame.has_star
                    && parts.len() > 1
                    && let Some(name) = parts.pop()
                {
                    self.facts.attributes.push(AttributeRef {
                        name,
                        of_expression: false,
                    });
                }
            }
            "FuncCall" => {
                let mut parts = frame.parts.into_iter().rev();
                let Some(name) = parts.next() else {
                    return Err(WalkError("function call without a name".into()));
                };
                self.facts.functions.push(FunctionRef {
                    schema: parts.next(),
                    name,
                    arg_count: frame.arg_count,
                });
            }
            "RangeVar" => self.add_relation(frame)?,
            "CommonTableExpr" => {
                if frame.ident.is_empty() {
                    return Err(WalkError("WITH query without a name".into()));
                }
                let [.., owner, with, node] = self.stack.as_slice() else {
                    return Err(WalkError("WITH query outside a statement".into()));
                };
                if node.name != "Node" || with.name != "WithClause" {
                    return Err(WalkError("WITH query outside a WITH clause".into()));
                }
                self.ctes.push(SeenCte {
                    id: frame.id,
                    name: frame.ident,
                    with: with.id,
                    owner: owner.id,
                });
            }
            "CopyStmt" => self.facts.copies.push(CopyRef {
                is_program: frame.is_program,
                has_filename: frame.has_filename,
            }),
            _ => {}
        }
        Ok(())
    }

    fn add_relation(&mut self, frame: Frame) -> Result<(), WalkError> {
        if frame.ident.is_empty() {
            return Err(WalkError("relation without a name".into()));
        }
        let scope = match self.stack.as_slice() {
            [.., owner, node] if node.name == "Node" => {
                if owner.name == "LockingClause" && owner.field == "locked_rels" {
                    return Ok(());
                }
                Some(self.stack.iter().map(|f| f.id).collect())
            }
            // Held directly by a statement: the target of a command, which is
            // always a real relation.
            _ => None,
        };
        self.relations.push(SeenRelation {
            schema: frame.schema,
            name: frame.ident,
            scope,
        });
        Ok(())
    }
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

#[derive(Debug)]
struct WalkError(String);

impl fmt::Display for WalkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WalkError {}

impl ser::Error for WalkError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

fn unexpected<T>(shape: &str) -> Result<T, WalkError> {
    Err(WalkError(format!("unexpected {shape} in the parse tree")))
}

/// The number of values and the shapes here are all prost generates for
/// `pg_query`: structs, one-of enums, options, lists and scalars.
impl Serializer for &mut Walker {
    type Ok = ();
    type Error = WalkError;
    type SerializeSeq = Self;
    type SerializeStruct = Self;
    type SerializeTuple = ser::Impossible<(), WalkError>;
    type SerializeTupleStruct = ser::Impossible<(), WalkError>;
    type SerializeTupleVariant = ser::Impossible<(), WalkError>;
    type SerializeMap = ser::Impossible<(), WalkError>;
    type SerializeStructVariant = ser::Impossible<(), WalkError>;

    fn serialize_struct(self, name: &'static str, _len: usize) -> Result<Self, WalkError> {
        self.push(name)?;
        Ok(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        value: &T,
    ) -> Result<(), WalkError> {
        value.serialize(self)
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), WalkError> {
        value.serialize(self)
    }

    fn serialize_none(self) -> Result<(), WalkError> {
        let Some((frame, outer)) = self.stack.split_last() else {
            return unexpected("empty value");
        };
        if frame.name == "RawStmt" && frame.field == "stmt" {
            return Err(WalkError("statement could not be read".into()));
        }
        if frame.name != "Node" {
            return Ok(());
        }
        let normal = outer
            .split_last()
            .is_some_and(|(parent, rest)| empty_node_is_normal(parent, rest));
        if normal {
            Ok(())
        } else {
            Err(WalkError(match outer.last() {
                Some(parent) => format!("unreadable node in {}.{}", parent.name, parent.field),
                None => "unreadable node".into(),
            }))
        }
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Self, WalkError> {
        let frame = self.top()?;
        frame.seq_len = len;
        frame.seq_position = 0;
        Ok(self)
    }

    fn serialize_str(self, value: &str) -> Result<(), WalkError> {
        let frame = self.top()?;
        match (frame.name, frame.field) {
            ("RangeVar", "schemaname") => frame.schema = value.to_owned(),
            ("RangeVar", "relname") | ("CommonTableExpr", "ctename") | ("String", "sval") => {
                frame.ident = value.to_owned();
            }
            ("CopyStmt", "filename") => frame.has_filename = !value.is_empty(),
            _ => {}
        }
        Ok(())
    }

    fn serialize_bool(self, value: bool) -> Result<(), WalkError> {
        let frame = self.top()?;
        match (frame.name, frame.field) {
            ("CopyStmt", "is_program") => frame.is_program = value,
            ("WithClause", "recursive") if value => {
                let id = frame.id;
                self.recursive_withs.insert(id);
            }
            _ => {}
        }
        Ok(())
    }

    fn serialize_i32(self, value: i32) -> Result<(), WalkError> {
        let frame = self.top()?;
        if (frame.name, frame.field) == ("ParamRef", "number") {
            self.facts.parameters.insert(value);
        }
        Ok(())
    }
    fn serialize_i64(self, _: i64) -> Result<(), WalkError> {
        Ok(())
    }
    fn serialize_u32(self, _: u32) -> Result<(), WalkError> {
        Ok(())
    }
    fn serialize_u64(self, _: u64) -> Result<(), WalkError> {
        Ok(())
    }
    fn serialize_f32(self, _: f32) -> Result<(), WalkError> {
        Ok(())
    }
    fn serialize_f64(self, _: f64) -> Result<(), WalkError> {
        Ok(())
    }

    fn serialize_i8(self, _: i8) -> Result<(), WalkError> {
        unexpected("i8")
    }
    fn serialize_i16(self, _: i16) -> Result<(), WalkError> {
        unexpected("i16")
    }
    fn serialize_u8(self, _: u8) -> Result<(), WalkError> {
        unexpected("u8")
    }
    fn serialize_u16(self, _: u16) -> Result<(), WalkError> {
        unexpected("u16")
    }
    fn serialize_char(self, _: char) -> Result<(), WalkError> {
        unexpected("char")
    }
    fn serialize_bytes(self, _: &[u8]) -> Result<(), WalkError> {
        unexpected("bytes")
    }
    fn serialize_unit(self) -> Result<(), WalkError> {
        unexpected("unit")
    }
    fn serialize_unit_struct(self, name: &'static str) -> Result<(), WalkError> {
        unexpected(name)
    }
    fn serialize_unit_variant(
        self,
        name: &'static str,
        _: u32,
        _: &'static str,
    ) -> Result<(), WalkError> {
        unexpected(name)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        _: &T,
    ) -> Result<(), WalkError> {
        unexpected(name)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, WalkError> {
        unexpected("tuple")
    }
    fn serialize_tuple_struct(
        self,
        name: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, WalkError> {
        unexpected(name)
    }
    fn serialize_tuple_variant(
        self,
        name: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, WalkError> {
        unexpected(name)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, WalkError> {
        unexpected("map")
    }
    fn serialize_struct_variant(
        self,
        name: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, WalkError> {
        unexpected(name)
    }
}

impl SerializeStruct for &mut Walker {
    type Ok = ();
    type Error = WalkError;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), WalkError> {
        let frame = self.top()?;
        frame.field = key;
        frame.seq_len = None;
        value.serialize(&mut **self)
    }

    fn skip_field(&mut self, key: &'static str) -> Result<(), WalkError> {
        Err(WalkError(format!("field {key} was skipped")))
    }

    fn end(self) -> Result<(), WalkError> {
        self.pop()
    }
}

impl SerializeSeq for &mut Walker {
    type Ok = ();
    type Error = WalkError;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WalkError> {
        self.top()?.seq_position += 1;
        value.serialize(&mut **self)
    }

    fn end(self) -> Result<(), WalkError> {
        Ok(())
    }
}
