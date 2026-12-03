use lsp_types::{Position, Range};
use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser, Tree};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Method {
    pub name: String,
    pub arity: Option<usize>,
    pub is_static: bool,
    pub range: Range,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Type {
    pub name: String,
    pub qualified: String,
    pub range: Range,
    pub methods: Vec<Method>,
    pub has_parents: bool,
}

#[derive(Default)]
pub struct Header {
    pub package: String,
    pub imports: Vec<String>,
}

pub fn parser() -> Parser {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_java::LANGUAGE.into())
        .expect("pinned Java grammar and Tree-sitter ABI must agree");
    parser
}

pub fn parse(parser: &mut Parser, source: &str) -> Option<Tree> {
    parser.parse(source, None)
}

pub fn byte_offset(source: &str, position: Position) -> Option<usize> {
    let mut lines = source.split_inclusive('\n');
    let mut offset = 0;
    for _ in 0..position.line {
        offset += lines.next()?.len();
    }
    let line = lines.next().unwrap_or("");
    let line = line.trim_end_matches(['\r', '\n']);
    let mut units = position.character;
    for (byte, ch) in line.char_indices() {
        if units == 0 {
            return Some(offset + byte);
        }
        units = units.checked_sub(ch.len_utf16() as u32)?;
    }
    (units == 0).then_some(offset + line.len())
}

fn position(source: &str, node: Node, end: bool) -> Position {
    let (byte, point) = if end {
        (node.end_byte(), node.end_position())
    } else {
        (node.start_byte(), node.start_position())
    };
    Position::new(
        point.row as u32,
        source[byte - point.column..byte].encode_utf16().count() as u32,
    )
}

fn range(source: &str, node: Node) -> Range {
    Range::new(position(source, node, false), position(source, node, true))
}

fn text<'a>(source: &'a str, node: Node) -> &'a str {
    &source[node.byte_range()]
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    // A cursor cannot outlive this function. Indexed traversal is local to each syntax node.
    (0..node.named_child_count()).filter_map(move |index| node.named_child(index))
}

fn is_type(node: Node) -> bool {
    matches!(
        node.kind(),
        "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration"
    )
}

pub fn header(source: &str, root: Node) -> Header {
    let mut header = Header::default();
    for node in children(root) {
        match node.kind() {
            "package_declaration" => {
                if let Some(name) = children(node)
                    .find(|child| matches!(child.kind(), "identifier" | "scoped_identifier"))
                {
                    header.package = compact_name(text(source, name));
                }
            }
            "import_declaration" => {
                let raw = text(source, node);
                if !raw.split_whitespace().any(|word| word == "static") && !raw.contains('*') {
                    if let Some(name) =
                        children(node).find(|child| child.kind() == "scoped_identifier")
                    {
                        header.imports.push(compact_name(text(source, name)));
                    }
                }
            }
            _ => {}
        }
    }
    header
}

fn compact_name(raw: &str) -> String {
    raw.chars().filter(|ch| !ch.is_whitespace()).collect()
}

fn has_parents(node: Node) -> bool {
    children(node).any(|child| {
        matches!(
            child.kind(),
            "superclass" | "super_interfaces" | "extends_interfaces"
        )
    })
}

pub fn types(source: &str, root: Node, context: &Header) -> Vec<Type> {
    children(root)
        .filter(|node| is_type(*node))
        .filter_map(|node| {
            let name_node = node.child_by_field_name("name")?;
            let name = text(source, name_node).to_owned();
            let qualified = qualify(&context.package, &name);
            let methods = node
                .child_by_field_name("body")
                .into_iter()
                .flat_map(children)
                .filter(|method| method.kind() == "method_declaration")
                .filter_map(|method| {
                    let name = method.child_by_field_name("name")?;
                    let params = method.child_by_field_name("parameters")?;
                    let arity = (!children(params)
                        .any(|parameter| parameter.kind() == "spread_parameter"))
                    .then(|| {
                        children(params)
                            .filter(|parameter| parameter.kind() == "formal_parameter")
                            .count()
                    });
                    Some(Method {
                        name: text(source, name).to_owned(),
                        arity,
                        is_static: children(method)
                            .find(|node| node.kind() == "modifiers")
                            .is_some_and(|modifier| {
                                text(source, modifier)
                                    .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                                    .any(|word| word == "static")
                            }),
                        range: range(source, name),
                    })
                })
                .collect();
            Some(Type {
                name,
                qualified,
                range: range(source, name_node),
                methods,
                has_parents: has_parents(node),
            })
        })
        .collect()
}

pub fn qualify(package: &str, name: &str) -> String {
    if package.is_empty() {
        name.to_owned()
    } else {
        format!("{package}.{name}")
    }
}

fn source_type(source: &str, node: Node) -> Option<String> {
    match node.kind() {
        "type_identifier" | "scoped_type_identifier" => Some(compact_name(text(source, node))),
        "generic_type" => source_type(source, node.named_child(0)?),
        _ => None,
    }
}

fn ancestors(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(Some(node), Node::parent)
}

fn binding<'a>(source: &str, node: Node<'a>, name: &str) -> Option<(Node<'a>, Option<String>)> {
    if matches!(
        node.kind(),
        "local_variable_declaration" | "field_declaration" | "constant_declaration"
    ) {
        let ty = node
            .child_by_field_name("type")
            .and_then(|ty| source_type(source, ty));
        children(node)
            .filter(|child| child.kind() == "variable_declarator")
            .find_map(|child| {
                let declaration = child.child_by_field_name("name")?;
                (text(source, declaration) == name).then(|| (declaration, ty.clone()))
            })
    } else {
        let declaration = node.child_by_field_name("name")?;
        (text(source, declaration) == name).then(|| {
            (
                declaration,
                node.child_by_field_name("type")
                    .and_then(|ty| source_type(source, ty)),
            )
        })
    }
}

enum Binding {
    Found(Range, Option<String>),
    Unknown,
    Absent,
}

fn lexical(source: &str, token: Node, name: &str) -> Binding {
    let before = token.start_byte();
    let find = |items: Vec<Node>, ordered: bool| {
        items.into_iter().rev().find_map(|item| {
            let (declaration, ty) = binding(source, item, name)?;
            (!ordered || declaration.start_byte() < before)
                .then(|| Binding::Found(range(source, declaration), ty))
        })
    };
    for scope in ancestors(token).skip(1) {
        let found = match scope.kind() {
            "block" | "constructor_body" => find(
                children(scope)
                    .filter(|node| node.kind() == "local_variable_declaration")
                    .collect(),
                true,
            ),
            "for_statement" => find(
                children(scope)
                    .filter(|node| node.kind() == "local_variable_declaration")
                    .collect(),
                true,
            ),
            "enhanced_for_statement" => (scope
                .child_by_field_name("body")
                .is_some_and(|body| body.start_byte() <= before))
            .then(|| find(vec![scope], false))
            .flatten(),
            "method_declaration" | "constructor_declaration" => scope
                .child_by_field_name("parameters")
                .and_then(|params| find(children(params).collect(), false)),
            "catch_clause" => find(
                children(scope)
                    .filter(|node| node.kind() == "catch_formal_parameter")
                    .collect(),
                false,
            ),
            "lambda_expression" => {
                if let Some(params) = scope.child_by_field_name("parameters") {
                    if params.kind() == "identifier" && text(source, params) == name {
                        return Binding::Found(range(source, params), None);
                    }
                    if let Some(param) = children(params)
                        .find(|param| param.kind() == "identifier" && text(source, *param) == name)
                    {
                        return Binding::Found(range(source, param), None);
                    }
                    find(children(params).collect(), false)
                } else {
                    return Binding::Unknown;
                }
            }
            // Flow-sensitive bindings and anonymous/local classes are not safe to resolve lexically.
            "switch_block_statement_group"
            | "switch_rule"
            | "object_creation_expression"
            | "try_with_resources_statement"
                if scope.kind() != "object_creation_expression"
                    || children(scope).any(|node| node.kind() == "class_body") =>
            {
                return Binding::Unknown;
            }
            "if_statement" | "while_statement" | "ternary_expression" => {
                let condition = scope.child_by_field_name("condition");
                if condition.is_some_and(|condition| {
                    let mut query = condition.walk();
                    condition
                        .children(&mut query)
                        .any(|child| child.kind() == "instanceof_expression")
                        || text(source, condition).contains("instanceof")
                }) {
                    return Binding::Unknown;
                }
                None
            }
            "class_body" | "interface_body" | "enum_body" => match find(
                children(scope)
                    .filter(|node| {
                        matches!(node.kind(), "field_declaration" | "constant_declaration")
                    })
                    .collect(),
                false,
            ) {
                None if scope.parent().is_some_and(has_parents) => return Binding::Unknown,
                result => result,
            },
            _ => None,
        };
        if let Some(result) = found {
            return result;
        }
    }
    Binding::Absent
}

fn this_field<'a>(
    source: &str,
    name: Node<'a>,
    access: Node<'a>,
) -> Option<(Node<'a>, Option<String>)> {
    if access.kind() != "field_access"
        || access.child_by_field_name("field") != Some(name)
        || access.child_by_field_name("object")?.kind() != "this"
    {
        return None;
    }
    let ty = ancestors(access).find(|node| is_type(*node))?;
    // Anonymous classes have their own 'this', not the nearest named declaration.
    if ancestors(access)
        .take_while(|node| *node != ty)
        .any(|node| {
            node.kind() == "object_creation_expression"
                && children(node).any(|child| child.kind() == "class_body")
        })
    {
        return None;
    }
    let body = ty.child_by_field_name("body")?;
    children(body)
        .filter(|node| node.kind() == "field_declaration")
        .find_map(|declaration| binding(source, declaration, text(source, name)))
}

pub enum Lookup {
    Local(Range),
    Type(String),
    Method(String, String, usize, bool),
}

fn owner(source: &str, token: Node, context: &Header) -> Option<String> {
    let ty = ancestors(token).find(|node| is_type(*node))?;
    if ty.parent()?.kind() != "program" {
        return None;
    }
    Some(qualify(
        &context.package,
        text(source, ty.child_by_field_name("name")?),
    ))
}

pub fn lookup(source: &str, root: Node, context: &Header, cursor: Position) -> Option<Lookup> {
    let offset = byte_offset(source, cursor)?;
    let token = root.named_descendant_for_byte_range(offset, offset.checked_add(1)?)?;
    let name = text(source, token);
    let parent = token.parent()?;
    if token.kind() == "type_identifier" {
        if parent.kind() == "scoped_type_identifier" {
            let whole = ancestors(token)
                .take_while(|node| {
                    matches!(node.kind(), "type_identifier" | "scoped_type_identifier")
                })
                .last()?;
            return (token.end_byte() == whole.end_byte())
                .then(|| Lookup::Type(compact_name(text(source, whole))));
        }
        return Some(Lookup::Type(name.to_owned()));
    }
    if token.kind() != "identifier" {
        return None;
    }
    if parent.kind() == "method_invocation" && parent.child_by_field_name("name") == Some(token) {
        let arity = children(parent.child_by_field_name("arguments")?)
            .filter(|node| !node.is_extra())
            .count();
        let mut static_access = false;
        let ty = match parent.child_by_field_name("object") {
            None => owner(source, token, context)?,
            Some(object) if object.kind() == "this" => owner(source, token, context)?,
            Some(object) if object.kind() == "identifier" => {
                let receiver = text(source, object);
                match lexical(source, object, receiver) {
                    Binding::Found(_, Some(ty)) => ty,
                    Binding::Absent if receiver.chars().next().is_some_and(char::is_uppercase) => {
                        static_access = true;
                        receiver.to_owned()
                    }
                    _ => return None,
                }
            }
            Some(object) if object.kind() == "field_access" => {
                this_field(source, object.child_by_field_name("field")?, object)?.1?
            }
            Some(object) if object.kind() == "object_creation_expression" => {
                source_type(source, object.child_by_field_name("type")?)?
            }
            _ => return None,
        };
        return Some(Lookup::Method(ty, name.to_owned(), arity, static_access));
    }
    if let Some(import) = ancestors(token).find(|node| node.kind() == "import_declaration") {
        let imported = children(import).find(|node| node.kind() == "scoped_identifier")?;
        let fq = compact_name(text(source, imported));
        return (token.end_byte() == imported.end_byte() && context.imports.contains(&fq))
            .then_some(Lookup::Type(fq));
    }
    if let Some((field, _)) = this_field(source, token, parent) {
        return Some(Lookup::Local(range(source, field)));
    }
    if matches!(
        parent.kind(),
        "field_access" | "scoped_identifier" | "method_reference"
    ) {
        return None;
    }
    match lexical(source, token, name) {
        Binding::Found(range, _) => Some(Lookup::Local(range)),
        Binding::Absent if name.chars().next().is_some_and(char::is_uppercase) => {
            Some(Lookup::Type(name.to_owned()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_and_crlf() {
        assert_eq!(byte_offset("😀a\r\nb", Position::new(0, 2)), Some(4));
        assert_eq!(byte_offset("😀a\r\nb", Position::new(0, 1)), None);
        assert_eq!(byte_offset("😀a\r\nb", Position::new(1, 0)), Some(7));
    }
}
