//! SQL 文本来源分析（工单 #90）：读源码，判断每一处交给数据库执行的 SQL 文本是由什么拼成的。只在测试里用，不进正式程序。
//!
//! 做法：把源码解析成语法树，顺着每个函数从上往下走，给每个变量记一条「来源」（[`Origin`]）：
//!   - 写死的文字、常量、`&'static str`、整数与布尔：可靠，怎么拼都行；
//!   - 函数参数、结构体字段：先记下是谁的第几个参数、哪个字段，走完全部代码后再去看每个调用处、每个填字段的地方传的是什么；
//!   - 其余一切（请求参数、表单、数据库里读出来的字、文件、环境变量、认不出来的写法）：不可靠。
//!
//! 走到执行 SQL 的调用（见 [`EXECUTE_METHODS`]）时，看第一个参数（SQL 文本）的来源，不可靠就报出来。
//!
//! 取舍：认不出来的一律算不可靠。宁可让写代码的人换成占位符，或到 `main.rs` 的例外清单里写明理由，也不默默放过。
//! 占位符不用特别照顾：`SqlArgs::push` 的返回值是 `$` 加整数，按上面的规则自然算可靠，而传给它的值不进 SQL 文本。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use syn::parse::Parser;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::{Expr, Member, Pat, Stmt, Type};

/// 执行（或预编译）SQL 的方法名：postgres 与 rusqlite 两个库里第一个参数是 SQL 文本的全部方法。
const EXECUTE_METHODS: &[&str] = &[
    "execute", "query", "query_one", "query_opt", "query_raw", "query_typed", "query_typed_raw", "batch_execute", "simple_query", "simple_query_raw",
    "prepare", "prepare_typed", "prepare_cached", "prepare_typed_cached", "prepare_with_flags", "query_row", "query_row_and_then", "execute_batch",
    "copy_in", "copy_out",
];
/// 数据库连接类型：写成 `Connection::execute(&连接, SQL)` 这种形式时，SQL 是第二个参数。
const DATABASE_TYPES: &[&str] = &["Connection", "Client", "Transaction", "GenericClient", "Savepoint"];
/// 结果是数字或布尔的标准库方法：拼进 SQL 也只是数字。
const NUMBER_METHODS: &[&str] = &["len", "count", "as_millis", "as_secs", "is_empty", "is_some", "is_none", "contains", "starts_with", "any", "all"];
/// 不改变文字来源的标准库方法：结果与被调用者同源。
const SAME_ORIGIN_METHODS: &[&str] = &[
    "to_owned", "clone", "cloned", "copied", "into", "as_str", "as_ref", "as_mut", "as_deref", "borrow", "trim", "iter", "iter_mut", "into_iter",
    "collect", "unwrap", "expect", "unwrap_or_default", "ok", "ok_or", "ok_or_else", "context", "with_context", "map_err", "rev", "skip", "take", "first",
    "last", "next", "get", "to_vec", "as_slice", "concat", "repeat", "filter", "chunks", "split", "lines", "peekable", "step_by",
];
/// 结果由被调用者与参数合成的标准库方法。
const COMBINE_METHODS: &[&str] = &["join", "replace", "replacen", "chain", "unwrap_or", "or"];
/// 参数是回调、结果由回调决定的标准库方法。
const CALLBACK_METHODS: &[&str] = &["map", "filter_map", "flat_map", "and_then", "then", "unwrap_or_else", "map_or", "map_or_else", "or_else", "then_some"];
/// 往变量里追加内容的标准库方法：变量的来源并上参数的来源。
const APPEND_METHODS: &[&str] = &["push_str", "push", "insert_str", "insert", "extend", "extend_from_slice", "append"];
/// 只是把参数包一层的函数（`类型::函数`）。
const WRAP_FUNCTIONS: &[&str] = &["String::from", "Box::new", "Arc::new", "Rc::new", "Cow::from"];
/// 造一个空值的函数。
const EMPTY_FUNCTIONS: &[&str] = &["String::new", "String::with_capacity", "Vec::new", "Vec::with_capacity"];
/// 不产生值（报错退出、断言、记日志）的宏。
const NO_VALUE_MACROS: &[&str] = &[
    "bail", "panic", "unreachable", "todo", "unimplemented", "assert", "assert_eq", "assert_ne", "debug_assert", "debug_assert_eq", "ensure", "println",
    "eprintln", "info", "warn", "error", "debug", "trace",
];
const NUMBER_TYPES: &[&str] = &["i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f32", "f64", "bool"];
/// 只是装东西的类型：看里面装的是什么。
const CONTAINER_TYPES: &[&str] = &["Option", "Vec", "Result", "Box", "Arc", "Rc", "Cow", "PageResult"];

/// 函数（或闭包）在分析器里的编号。
type FnId = usize;

/// 要到别处才能确定的来源：哪里传进来的值，以及取的是它的第几个分量（值是元组时，一层一个数）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Pending {
    from: Entrance,
    part_of: Vec<usize>,
    joined_at: Option<Joint>,
}

/// 拼接的地方：哪一处 SQL 文字、哪个花括号。报错时指到这里，改的就是这一行。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Joint {
    place: Place,
    hole: String,
}

/// 不可靠的原因，以及它是在哪拼进 SQL 的（还没拼进去时为 None）。
#[derive(Debug, Clone)]
struct Cause {
    reason: String,
    joined_at: Option<Joint>,
}

/// 值从哪里进来。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Entrance {
    /// 某个函数的第几个参数（方法的 self 算第 0 个）
    Param(FnId, usize),
    /// 某个结构体的某个字段
    Field(String, String),
}

/// 一个值的文字从哪来。默认值 = 可靠（写死的文字、数字）。
#[derive(Debug, Clone, Default)]
pub struct Origin {
    /// 不可靠的原因；None = 目前没发现不可靠
    unsafe_because: Option<Cause>,
    /// 还要去调用处、填字段处核对的来源
    pending: BTreeSet<Pending>,
    /// 元组的各个分量（分开记，免得「SQL 片段, 参数值」里的参数值连累片段）
    parts: Vec<Origin>,
    /// 类型名（用来找方法与字段）
    type_name: Option<String>,
    /// 是函数或闭包时，对应的编号
    callables: Vec<FnId>,
    /// 是预编译好的语句：再执行它时，参数里已经没有 SQL 文本
    prepared: bool,
}

impl Origin {
    fn waiting_for(from: Entrance) -> Origin {
        Origin { pending: BTreeSet::from([Pending { from, part_of: Vec::new(), joined_at: None }]), ..Origin::default() }
    }
    fn fixed() -> Origin {
        Origin::default()
    }
    fn untrusted(reason: impl Into<String>) -> Origin {
        Origin { unsafe_because: Some(Cause { reason: reason.into(), joined_at: None }), ..Origin::default() }
    }
    fn typed(mut self, name: Option<String>) -> Origin {
        self.type_name = name.or(self.type_name);
        self
    }
    /// 两个来源合成一个：有一个不可靠，合起来就不可靠。
    fn merge(mut self, other: &Origin) -> Origin {
        // 元组分量个数对不上就摊平，不丢掉任何一个分量
        if self.parts.len() == other.parts.len() {
            self.parts = self.parts.into_iter().zip(&other.parts).map(|(a, b)| a.merge(b)).collect();
        } else if self.parts.is_empty() && self.is_plain_fixed() {
            self.parts = other.parts.clone();
        } else if !(other.parts.is_empty() && other.is_plain_fixed()) {
            let (left, right) = (self.flatten(), other.flatten());
            return left.merge(&right);
        }
        self.unsafe_because = self.unsafe_because.or_else(|| other.unsafe_because.clone());
        self.pending.extend(other.pending.iter().cloned());
        self.type_name = self.type_name.or_else(|| other.type_name.clone());
        self.callables.extend(&other.callables);
        self.prepared |= other.prepared;
        self
    }
    /// 记下「在这里拼进了 SQL」；先前已经记过的（更里层的 SQL 片段）不改。
    fn joined(mut self, joint: &Option<Joint>) -> Origin {
        if let Some(cause) = &mut self.unsafe_because {
            cause.joined_at = cause.joined_at.take().or_else(|| joint.clone());
        }
        self.pending = std::mem::take(&mut self.pending)
            .into_iter()
            .map(|p| Pending { joined_at: p.joined_at.or_else(|| joint.clone()), ..p })
            .collect();
        self.parts = std::mem::take(&mut self.parts).into_iter().map(|p| p.joined(joint)).collect();
        self
    }
    fn is_plain_fixed(&self) -> bool {
        self.unsafe_because.is_none() && self.pending.is_empty()
    }
    /// 把各分量并进自身（当整体使用时）。
    fn flatten(&self) -> Origin {
        let mut whole = Origin { parts: Vec::new(), ..self.clone() };
        for part in &self.parts {
            whole = whole.merge(&part.flatten());
        }
        whole
    }
    fn part(&self, index: usize) -> Origin {
        match self.parts.get(index) {
            Some(part) => part.clone(),
            None => {
                let mut whole = Origin { type_name: None, ..self.flatten() };
                whole.pending = whole.pending.into_iter().map(|mut p| {
                    p.part_of.push(index);
                    p
                }).collect();
                whole
            }
        }
    }
    /// 按层取分量。
    fn part_at(&self, path: &[usize]) -> Origin {
        path.iter().fold(self.clone(), |value, &index| value.part(index))
    }
}

/// 代码里的一个位置。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub file: String,
    pub line: usize,
    /// 所在函数
    pub function: String,
}

/// 一处问题。
#[derive(Debug, Clone)]
pub struct Finding {
    /// 要改的地方：拼接的那一行（看不出是在哪拼的，就是执行的那一行）
    pub place: Place,
    /// 给人看的说明
    pub message: String,
}

/// 一个函数的定义。
struct Function {
    name: String,
    /// 所属类型（impl 块）；普通函数为 None
    owner: Option<String>,
    file: String,
    signature: Option<&'static syn::Signature>,
    body: Option<&'static syn::Block>,
}

struct Call {
    targets: Vec<FnId>,
    arguments: Vec<Origin>,
}

/// 结构体：字段名 → 类型；from_outside = 能从 JSON 等外部数据直接读出来（Deserialize），字段一律不可靠。
struct Struct {
    fields: HashMap<String, &'static Type>,
    from_outside: bool,
}

/// 走一个函数时的现场：逐层作用域里的变量，以及已见到的返回值。
struct Scope {
    function: String,
    file: String,
    owner: Option<String>,
    variables: Vec<HashMap<String, Origin>>,
    returned: Vec<Origin>,
}

#[derive(Default)]
pub struct Analyzer {
    functions: Vec<Function>,
    by_name: HashMap<String, Vec<FnId>>,
    structs: HashMap<String, Struct>,
    /// 解引用到另一个类型的类型（`impl Deref`）：自己没有的字段、方法到那个类型上找
    derefs: HashMap<String, String>,
    /// 运行时才有内容的静态量（带锁、延迟初始化的）：名字虽是大写，内容不是写死的
    runtime_statics: HashSet<String>,
    results: HashMap<FnId, Option<Origin>>,
    calls: Vec<Call>,
    /// 给字段填的值：（结构体, 字段, 来源）
    field_values: Vec<(String, String, Origin)>,
    executed: BTreeMap<Place, Origin>,
    /// 发现的问题：（要改的地方, 花括号）→ 说明；同一处只报一次
    findings: BTreeMap<(Place, String), String>,
    /// 结果当可靠处理的函数（文件, 函数名）：自己负责检查或加引号，见 main.rs
    trusted: HashSet<(String, String)>,
}

/// 读一批源文件：给出（相对路径, 内容），返回分析结果。
pub fn analyze(sources: &[(String, String)], trusted: &[(&str, &str)]) -> Report {
    let mut analyzer = Analyzer { trusted: trusted.iter().map(|(file, name)| (file.to_string(), name.to_string())).collect(), ..Analyzer::default() };
    for (file, text) in sources {
        // 语法树在整个测试进程里只建一次，放着不释放，省去到处写生命周期
        let tree: &'static syn::File = Box::leak(Box::new(syn::parse_file(text).unwrap_or_else(|error| panic!("{file} 解析不了：{error}"))));
        Collector { analyzer: &mut analyzer, file, owner: None }.visit_file(tree);
    }
    for id in 0..analyzer.functions.len() {
        analyzer.result_of(id);
    }
    analyzer.settle();
    Report {
        executed: analyzer.executed.len(),
        findings: analyzer.findings.into_iter().map(|((place, _), message)| Finding { place, message }).collect(),
        functions: analyzer.functions.iter().filter(|f| f.body.is_some()).map(|f| (f.file.clone(), f.name.clone())).collect(),
    }
}

/// 分析结果。
pub struct Report {
    /// 查了多少处执行 SQL 的地方
    pub executed: usize,
    /// 有问题的地方
    pub findings: Vec<Finding>,
    /// 全部函数（文件, 名字），用来核对例外清单没有过期
    pub functions: HashSet<(String, String)>,
}

/// 收集一个目录下的正式代码（跳过测试模块），返回（相对 root 的路径, 内容）。
pub fn production_sources(root: &Path, directory: &Path) -> Vec<(String, String)> {
    let mut texts: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut folders = vec![directory.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).unwrap_or_else(|error| panic!("读 {}：{error}", folder.display())) {
            let path = entry.expect("读目录").path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path).expect("读源文件");
                texts.insert(path, text);
            }
        }
    }
    // `#[cfg(test)] mod 名字;` 指向的文件与同名目录不算正式代码
    let mut test_only: Vec<PathBuf> = Vec::new();
    for (path, text) in &texts {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let folder = path.parent().expect("源文件都在目录里");
        let home = if matches!(stem, "lib" | "main" | "mod") { folder.to_path_buf() } else { folder.join(stem) };
        for item in &syn::parse_file(text).unwrap_or_else(|error| panic!("{} 解析不了：{error}", path.display())).items {
            if let syn::Item::Mod(module) = item
                && module.content.is_none()
                && is_test_only(&module.attrs)
            {
                test_only.push(home.join(module.ident.to_string()));
            }
        }
    }
    texts
        .into_iter()
        .filter(|(path, _)| !test_only.iter().any(|m| path.starts_with(m) || *path == m.with_extension("rs")))
        .map(|(path, text)| (path.strip_prefix(root).expect("在根目录下").to_string_lossy().replace('\\', "/"), text))
        .collect()
}

fn is_test_only(attributes: &[syn::Attribute]) -> bool {
    attributes.iter().any(|a| {
        a.path().is_ident("test") || (a.path().is_ident("cfg") && a.parse_args::<syn::Path>().is_ok_and(|p| p.is_ident("test")))
    })
}

fn last_name(path: &syn::Path) -> String {
    path.segments.last().map(|s| s.ident.to_string()).unwrap_or_default()
}

/// 类型是不是只可能装写死的文字或数字：`&'static str`、整数、布尔，以及它们的 Option、数组等。
fn is_fixed_type(ty: &Type) -> bool {
    match ty {
        Type::Reference(r) => match &*r.elem {
            Type::Path(p) if p.path.is_ident("str") => r.lifetime.as_ref().is_some_and(|l| l.ident == "static"),
            inner => is_fixed_type(inner),
        },
        Type::Paren(p) => is_fixed_type(&p.elem),
        Type::Array(a) => is_fixed_type(&a.elem),
        Type::Slice(s) => is_fixed_type(&s.elem),
        Type::Tuple(t) => t.elems.iter().all(is_fixed_type),
        Type::Path(p) => {
            let name = last_name(&p.path);
            NUMBER_TYPES.contains(&name.as_str()) || (CONTAINER_TYPES.contains(&name.as_str()) && inner_type(p).is_some_and(is_fixed_type))
        }
        _ => false,
    }
}

/// 尖括号里的第一个类型（`Result<T, E>` 的 T）。
fn inner_type(path: &syn::TypePath) -> Option<&Type> {
    let syn::PathArguments::AngleBracketed(list) = &path.path.segments.last()?.arguments else { return None };
    list.args.iter().find_map(|a| if let syn::GenericArgument::Type(t) = a { Some(t) } else { None })
}

/// 剥掉引用与容器，取里面的类型。
fn bare_type(ty: &Type) -> &Type {
    match ty {
        Type::Reference(r) => bare_type(&r.elem),
        Type::Paren(p) => bare_type(&p.elem),
        Type::Slice(s) => bare_type(&s.elem),
        Type::Array(a) => bare_type(&a.elem),
        Type::Path(p) if CONTAINER_TYPES.contains(&last_name(&p.path).as_str()) => inner_type(p).map_or(ty, bare_type),
        _ => ty,
    }
}

fn type_name(ty: &Type, owner: &Option<String>) -> Option<String> {
    let Type::Path(p) = bare_type(ty) else { return None };
    let name = last_name(&p.path);
    if name == "Self" { owner.clone() } else { Some(name) }
}

/// 按声明的类型收窄来源：声明成数字或 `&'static str` 的就是可靠的；元组逐个分量看。
fn narrow(origin: Origin, ty: &Type, owner: &Option<String>) -> Origin {
    if is_fixed_type(ty) {
        return Origin { type_name: origin.type_name, ..Origin::fixed() };
    }
    if let Type::Tuple(t) = bare_type(ty)
        && !t.elems.is_empty()
    {
        let parts = t.elems.iter().enumerate().map(|(i, elem)| narrow(origin.part(i), elem, owner)).collect();
        return Origin { parts, ..Origin::fixed() };
    }
    origin.typed(type_name(ty, owner))
}

// ---------------------------------------------------------------------------------------------
// 第一遍：登记全部函数与结构体
// ---------------------------------------------------------------------------------------------

struct Collector<'a> {
    analyzer: &'a mut Analyzer,
    file: &'a str,
    owner: Option<String>,
}

impl Collector<'_> {
    fn add(&mut self, signature: &'static syn::Signature, body: Option<&'static syn::Block>) {
        let name = signature.ident.to_string();
        let id = self.analyzer.functions.len();
        self.analyzer.functions.push(Function { name: name.clone(), owner: self.owner.clone(), file: self.file.to_string(), signature: Some(signature), body });
        self.analyzer.by_name.entry(name).or_default().push(id);
    }
}

impl Visit<'static> for Collector<'_> {
    fn visit_item_mod(&mut self, module: &'static syn::ItemMod) {
        if !is_test_only(&module.attrs) {
            syn::visit::visit_item_mod(self, module);
        }
    }
    fn visit_item_fn(&mut self, function: &'static syn::ItemFn) {
        if is_test_only(&function.attrs) {
            return;
        }
        let owner = self.owner.take();
        self.add(&function.sig, Some(&function.block));
        syn::visit::visit_item_fn(self, function);
        self.owner = owner;
    }
    fn visit_item_impl(&mut self, block: &'static syn::ItemImpl) {
        if is_test_only(&block.attrs) {
            return;
        }
        let outer = std::mem::replace(&mut self.owner, type_name(&block.self_ty, &None));
        for item in &block.items {
            if let syn::ImplItem::Type(target) = item
                && target.ident == "Target"
                && let (Some(from), Some(to)) = (self.owner.clone(), type_name(&target.ty, &None))
            {
                self.analyzer.derefs.insert(from, to);
            }
        }
        syn::visit::visit_item_impl(self, block);
        self.owner = outer;
    }
    fn visit_impl_item_fn(&mut self, function: &'static syn::ImplItemFn) {
        if !is_test_only(&function.attrs) {
            self.add(&function.sig, Some(&function.block));
            syn::visit::visit_impl_item_fn(self, function);
        }
    }
    fn visit_trait_item_fn(&mut self, function: &'static syn::TraitItemFn) {
        self.add(&function.sig, function.default.as_ref());
    }
    fn visit_item_struct(&mut self, item: &'static syn::ItemStruct) {
        let from_outside = item.attrs.iter().any(|a| {
            a.path().is_ident("derive") && matches!(&a.meta, syn::Meta::List(list) if list.tokens.to_string().contains("Deserialize"))
        });
        let fields = item.fields.iter().enumerate().map(|(i, f)| (f.ident.as_ref().map_or(i.to_string(), |n| n.to_string()), &f.ty)).collect();
        // 同名结构体（不同模块）并在一起看：字段取并集，只要有一个能从外部读入就按不可靠算
        let known = self.analyzer.structs.entry(item.ident.to_string()).or_insert_with(|| Struct { fields: HashMap::new(), from_outside: false });
        known.from_outside |= from_outside;
        let fields: HashMap<String, &'static Type> = fields;
        for (name, ty) in fields {
            let fixed_before = known.fields.get(&name).is_none_or(|t| is_fixed_type(t));
            if fixed_before {
                known.fields.insert(name, ty);
            }
        }
    }
    fn visit_item_static(&mut self, item: &'static syn::ItemStatic) {
        let ty = type_name(&item.ty, &None).unwrap_or_default();
        if ty.ends_with("Lock") || ty.ends_with("Cell") || ty == "Mutex" {
            self.analyzer.runtime_statics.insert(item.ident.to_string());
        }
    }
    fn visit_item_macro(&mut self, item: &'static syn::ItemMacro) {
        // 自定义宏的内容展开后才看得懂：里面直接执行 SQL 的不许有
        self.analyzer.reject_unreadable(self.file, &item.mac, "macro_rules");
    }
}

// ---------------------------------------------------------------------------------------------
// 第二遍：逐个函数从上往下走
// ---------------------------------------------------------------------------------------------

impl Analyzer {
    /// 解析不了的宏：里面出现执行 SQL 的方法就报，不默默放过。
    fn reject_unreadable(&mut self, file: &str, mac: &syn::Macro, function: &str) {
        let text = mac.tokens.to_string();
        if EXECUTE_METHODS.iter().any(|m| text.contains(&format!(". {m} (")) || text.contains(&format!(".{m}("))) {
            let place = Place { file: file.to_string(), line: mac.span().start().line, function: function.to_string() };
            self.findings.insert((place, String::new()), "宏里执行 SQL，检查程序看不进去，请写成普通函数".into());
        }
    }

    /// 函数返回值的来源（用它自己的参数表示），每个函数只走一遍。
    fn result_of(&mut self, id: FnId) -> Origin {
        match self.results.get(&id) {
            Some(Some(done)) => return done.clone(),
            Some(None) => return Origin::untrusted("递归函数的结果"),
            None => {}
        }
        let Function { name, owner, file, signature: Some(signature), body, .. } = &self.functions[id] else {
            return Origin::untrusted("看不到定义的函数");
        };
        let (name, owner, file, signature, body) = (name.clone(), owner.clone(), file.clone(), *signature, *body);
        self.results.insert(id, None);
        let mut scope = Scope { function: name.clone(), file: file.clone(), owner: owner.clone(), variables: vec![HashMap::new()], returned: Vec::new() };
        for (index, input) in signature.inputs.iter().enumerate() {
            let origin = Origin::waiting_for(Entrance::Param(id, index));
            match input {
                syn::FnArg::Receiver(_) => {
                    let value = origin.typed(owner.clone());
                    scope.variables[0].insert("self".into(), value);
                }
                syn::FnArg::Typed(typed) => {
                    let value = narrow(origin, &typed.ty, &owner);
                    self.bind(&mut scope, &typed.pat, value);
                }
            }
        }
        let mut result = match body {
            Some(block) => self.block(&mut scope, block),
            None => Origin::untrusted("只有声明的接口方法"),
        };
        for value in std::mem::take(&mut scope.returned) {
            result = result.merge(&value);
        }
        if let syn::ReturnType::Type(_, ty) = &signature.output {
            result = narrow(result, ty, &owner);
        } else {
            result = Origin::fixed();
        }
        if self.trusted.contains(&(file, name)) {
            result = Origin::fixed();
        }
        self.results.insert(id, Some(result.clone()));
        result
    }

    /// 用 arguments 调用 targets（同名的可能有几个，都算上），返回结果的来源；这次调用记下来，供最后核对参数用。
    fn call(&mut self, targets: Vec<FnId>, arguments: Vec<Origin>) -> Origin {
        // 参数里带着回调：对方会拿什么去调它，这里看不到，回调收到的参数一律按不可靠算
        for argument in &arguments {
            self.hand_over(argument);
        }
        let mut result: Option<Origin> = None;
        for &target in &targets {
            let own = self.result_of(target);
            let filled = fill_in(&own, target, &arguments);
            result = Some(match result {
                Some(before) => before.merge(&filled),
                None => filled,
            });
        }
        self.calls.push(Call { targets, arguments });
        result.unwrap_or_else(|| Origin::untrusted("认不出的调用"))
    }

    /// 记一处问题，executed 是最后在哪执行。同一处拼接会从很多条路走到，只报一次，指到拼接的那一行。
    fn report(&mut self, cause: &Cause, executed: &Place) {
        let (key, message) = match &cause.joined_at {
            Some(Joint { place, hole }) => (
                (place.clone(), hole.clone()),
                format!("{hole} 直接拼进了 SQL 文本，而它不是写死的文字或数字（最后在 {}:{} 执行）", executed.file, executed.line),
            ),
            None => ((executed.clone(), String::new()), format!("执行的 SQL 文本不是写死的：{}", cause.reason)),
        };
        self.findings.entry(key).or_insert(message);
    }

    /// 走完以后，把「要到调用处核对」的来源逐个追到底。
    fn settle(&mut self) {
        for (executed, origin) in self.executed.clone() {
            if let Some(cause) = &origin.unsafe_because {
                self.report(cause, &executed);
            }
            let mut seen: BTreeSet<Pending> = BTreeSet::new();
            let mut queue: Vec<Pending> = origin.pending.into_iter().collect();
            while let Some(pending) = queue.pop() {
                if !seen.insert(pending.clone()) {
                    continue;
                }
                let sources: Vec<Origin> = match &pending.from {
                    Entrance::Param(function, index) => self
                        .calls
                        .iter()
                        .filter(|c| c.targets.contains(function))
                        .filter_map(|c| c.arguments.get(*index))
                        .map(|value| value.part_at(&pending.part_of).flatten().joined(&pending.joined_at))
                        .collect(),
                    Entrance::Field(owner, field) => self
                        .field_values
                        .iter()
                        .filter(|(o, f, _)| o == owner && f == field)
                        .map(|(_, _, value)| value.part_at(&pending.part_of).flatten().joined(&pending.joined_at))
                        .collect(),
                };
                if let (true, Entrance::Param(function, _)) = (sources.is_empty(), &pending.from) {
                    let reason = format!("函数 {} 的参数（没找到谁调用它，看不出传的是什么）", self.functions[*function].name);
                    self.report(&Cause { reason, joined_at: pending.joined_at.clone() }, &executed);
                }
                for value in sources {
                    if let Some(cause) = &value.unsafe_because {
                        self.report(cause, &executed);
                    }
                    queue.extend(value.pending);
                }
            }
        }
    }

    /// 把一个值当文字用。结构体转成文字要看它的 Display 写了什么，检查程序不去猜，按不可靠算。
    fn as_text(&self, value: Origin) -> Origin {
        match &value.type_name {
            Some(name) if self.structs.contains_key(name) => Origin::untrusted(format!("结构体 {name} 转成的文字")),
            _ => value.flatten(),
        }
    }

    fn place(&self, scope: &Scope, spanned: &impl Spanned) -> Place {
        Place { file: scope.file.clone(), line: spanned.span().start().line, function: scope.function.clone() }
    }

    fn lookup(&self, scope: &Scope, name: &str) -> Option<Origin> {
        scope.variables.iter().rev().find_map(|layer| layer.get(name)).cloned()
    }

    /// 变量被追加、改写：来源并进去（不覆盖，分支、循环里改的也不会漏）。
    fn absorb(&mut self, scope: &mut Scope, target: &'static Expr, value: &Origin) {
        match target {
            Expr::Path(p) => {
                if let Some(name) = p.path.get_ident().map(|i| i.to_string())
                    && let Some(slot) = scope.variables.iter_mut().rev().find_map(|layer| layer.get_mut(&name))
                {
                    *slot = std::mem::take(slot).merge(value);
                }
            }
            Expr::Reference(r) => self.absorb(scope, &r.expr, value),
            Expr::Unary(u) => self.absorb(scope, &u.expr, value),
            Expr::Paren(p) => self.absorb(scope, &p.expr, value),
            Expr::Index(i) => self.absorb(scope, &i.expr, value),
            Expr::Field(f) => {
                let base = self.expr(scope, &f.base);
                if let (Some(owner), Member::Named(field)) = (base.type_name, &f.member) {
                    self.field_values.push((owner, field.to_string(), value.clone()));
                }
            }
            _ => {}
        }
    }

    /// 取字段：字段声明成固定文字或数字的可靠；能从外部读入的不可靠；其余到填字段的地方核对。
    fn field(&self, base: &Origin, field: &str) -> Origin {
        if let Ok(index) = field.parse::<usize>()
            && base.type_name.as_ref().is_none_or(|t| !self.structs.contains_key(t))
        {
            return base.part(index);
        }
        let Some(owner) = base.type_name.clone() else {
            return Origin { type_name: None, ..base.flatten() };
        };
        let Some(known) = self.structs.get(&owner) else {
            if let Some(target) = self.derefs.get(&owner) {
                return self.field(&base.clone().typed(Some(target.clone())), field);
            }
            return Origin::untrusted(format!("{owner} 的 {field}"));
        };
        let Some(ty) = known.fields.get(field) else {
            if let Some(target) = self.derefs.get(&owner) {
                return self.field(&base.clone().typed(Some(target.clone())), field);
            }
            return Origin::untrusted(format!("{owner} 没有登记的字段 {field}"));
        };
        let origin = if known.from_outside {
            Origin::untrusted(format!("{owner}.{field} 是从外部数据读进来的"))
        } else {
            Origin::waiting_for(Entrance::Field(owner.clone(), field.to_string()))
        };
        narrow(origin, ty, &Some(owner))
    }

    fn bind(&mut self, scope: &mut Scope, pattern: &'static Pat, value: Origin) {
        match pattern {
            Pat::Ident(p) => {
                if let Some((_, inner)) = &p.subpat {
                    self.bind(scope, inner, value.clone());
                }
                scope.variables.last_mut().expect("至少一层").insert(p.ident.to_string(), value);
            }
            Pat::Type(p) => {
                let value = narrow(value, &p.ty, &scope.owner);
                self.bind(scope, &p.pat, value);
            }
            Pat::Reference(p) => self.bind(scope, &p.pat, value),
            Pat::Paren(p) => self.bind(scope, &p.pat, value),
            Pat::Tuple(p) => p.elems.iter().enumerate().for_each(|(i, elem)| self.bind(scope, elem, value.part(i))),
            Pat::TupleStruct(p) if p.elems.len() == 1 => self.bind(scope, &p.elems[0], value),
            Pat::TupleStruct(p) => p.elems.iter().enumerate().for_each(|(i, elem)| self.bind(scope, elem, value.part(i))),
            Pat::Slice(p) => p.elems.iter().for_each(|elem| self.bind(scope, elem, value.clone())),
            Pat::Or(p) => p.cases.iter().for_each(|case| self.bind(scope, case, value.clone())),
            Pat::Struct(p) => {
                let owner = value.clone().typed(Some(last_name(&p.path)));
                for field in &p.fields {
                    let Member::Named(name) = &field.member else { continue };
                    let inner = self.field(&owner, &name.to_string());
                    self.bind(scope, &field.pat, inner);
                }
            }
            _ => {}
        }
    }

    fn block(&mut self, scope: &mut Scope, block: &'static syn::Block) -> Origin {
        scope.variables.push(HashMap::new());
        let mut last = Origin::fixed();
        for statement in &block.stmts {
            last = Origin::fixed();
            match statement {
                Stmt::Local(local) => {
                    let value = match &local.init {
                        Some(init) => {
                            let value = self.expr(scope, &init.expr);
                            if let Some((_, otherwise)) = &init.diverge {
                                self.expr(scope, otherwise);
                            }
                            value
                        }
                        None => Origin::fixed(),
                    };
                    self.bind(scope, &local.pat, value);
                }
                Stmt::Expr(expr, semicolon) => {
                    let value = self.expr(scope, expr);
                    if semicolon.is_none() {
                        last = value;
                    }
                }
                Stmt::Macro(m) => {
                    let value = self.macro_call(scope, &m.mac);
                    if m.semi_token.is_none() {
                        last = value;
                    }
                }
                Stmt::Item(_) => {} // 函数里定义的函数已在第一遍登记
            }
        }
        scope.variables.pop();
        last
    }

    fn expr(&mut self, scope: &mut Scope, expr: &'static Expr) -> Origin {
        match expr {
            Expr::Lit(_) | Expr::Infer(_) | Expr::Continue(_) | Expr::Range(_) => Origin::fixed(),
            Expr::Paren(e) => self.expr(scope, &e.expr),
            Expr::Group(e) => self.expr(scope, &e.expr),
            Expr::Reference(e) => self.expr(scope, &e.expr),
            Expr::Try(e) => self.expr(scope, &e.expr),
            Expr::Await(e) => self.expr(scope, &e.base),
            Expr::Unary(e) => self.expr(scope, &e.expr),
            Expr::Unsafe(e) => self.block(scope, &e.block),
            Expr::Block(e) => self.block(scope, &e.block),
            Expr::Async(e) => self.block(scope, &e.block),
            Expr::Const(e) => self.block(scope, &e.block),
            Expr::Cast(e) => {
                let value = self.expr(scope, &e.expr);
                narrow(value, &e.ty, &scope.owner)
            }
            Expr::Index(e) => {
                self.expr(scope, &e.index);
                self.expr(scope, &e.expr)
            }
            Expr::Tuple(e) => Origin { parts: e.elems.iter().map(|x| self.expr(scope, x)).collect(), ..Origin::fixed() },
            Expr::Array(e) => self.combine(scope, e.elems.iter()),
            Expr::Repeat(e) => {
                self.expr(scope, &e.len);
                self.expr(scope, &e.expr)
            }
            Expr::Path(e) => self.path(scope, &e.path),
            Expr::Field(e) => {
                let base = self.expr(scope, &e.base);
                let name = match &e.member {
                    Member::Named(n) => n.to_string(),
                    Member::Unnamed(i) => i.index.to_string(),
                };
                self.field(&base, &name)
            }
            Expr::Struct(e) => {
                let owner = match last_name(&e.path) {
                    name if name == "Self" => scope.owner.clone().unwrap_or(name),
                    name => name,
                };
                for field in &e.fields {
                    let value = self.expr(scope, &field.expr);
                    let name = match &field.member {
                        Member::Named(n) => n.to_string(),
                        Member::Unnamed(i) => i.index.to_string(),
                    };
                    self.field_values.push((owner.clone(), name, value));
                }
                if let Some(rest) = &e.rest {
                    self.expr(scope, rest);
                }
                Origin::fixed().typed(Some(owner))
            }
            Expr::Binary(e) => {
                let (left, right) = (self.expr(scope, &e.left), self.expr(scope, &e.right));
                match e.op {
                    syn::BinOp::Add(_) => {
                        let joint = Some(Joint { place: self.place(scope, e), hole: "用 + 接上的内容".into() });
                        self.as_text(left).merge(&self.as_text(right).joined(&joint))
                    }
                    syn::BinOp::AddAssign(_) => {
                        self.absorb(scope, &e.left, &right);
                        Origin::fixed()
                    }
                    _ => Origin::fixed(), // 比较与算术：结果是布尔或数字
                }
            }
            Expr::Assign(e) => {
                let value = self.expr(scope, &e.right);
                self.absorb(scope, &e.left, &value);
                Origin::fixed()
            }
            Expr::Let(e) => {
                let value = self.expr(scope, &e.expr);
                self.bind(scope, &e.pat, value);
                Origin::fixed()
            }
            Expr::If(e) => {
                scope.variables.push(HashMap::new());
                self.expr(scope, &e.cond);
                let mut value = self.block(scope, &e.then_branch);
                scope.variables.pop();
                if let Some((_, otherwise)) = &e.else_branch {
                    value = value.merge(&self.expr(scope, otherwise));
                }
                value
            }
            Expr::Match(e) => {
                let subject = self.expr(scope, &e.expr);
                let mut value: Option<Origin> = None;
                for arm in &e.arms {
                    scope.variables.push(HashMap::new());
                    self.bind(scope, &arm.pat, subject.clone());
                    if let Some((_, guard)) = &arm.guard {
                        self.expr(scope, guard);
                    }
                    let body = self.expr(scope, &arm.body);
                    scope.variables.pop();
                    value = Some(match value {
                        Some(before) => before.merge(&body),
                        None => body,
                    });
                }
                value.unwrap_or_default()
            }
            Expr::ForLoop(e) => {
                let items = self.expr(scope, &e.expr);
                // 走两遍：第一遍里后面才改的变量，第二遍开头就带着改过的来源
                for _ in 0..2 {
                    scope.variables.push(HashMap::new());
                    self.bind(scope, &e.pat, items.clone());
                    self.block(scope, &e.body);
                    scope.variables.pop();
                }
                Origin::fixed()
            }
            Expr::While(e) => {
                for _ in 0..2 {
                    scope.variables.push(HashMap::new());
                    self.expr(scope, &e.cond);
                    self.block(scope, &e.body);
                    scope.variables.pop();
                }
                Origin::fixed()
            }
            Expr::Loop(e) => {
                for _ in 0..2 {
                    self.block(scope, &e.body);
                }
                Origin::untrusted("loop 循环的结果")
            }
            Expr::Return(e) => {
                if let Some(value) = &e.expr {
                    let value = self.expr(scope, value);
                    scope.returned.push(value);
                }
                Origin::fixed()
            }
            Expr::Break(e) => {
                if let Some(value) = &e.expr {
                    self.expr(scope, value);
                }
                Origin::fixed()
            }
            Expr::Closure(e) => self.closure(scope, e),
            Expr::Macro(e) => self.macro_call(scope, &e.mac),
            Expr::Call(e) => self.function_call(scope, e),
            Expr::MethodCall(e) => self.method_call(scope, e),
            _ => Origin::untrusted("检查程序认不出的写法"),
        }
    }

    fn combine(&mut self, scope: &mut Scope, items: impl Iterator<Item = &'static Expr>) -> Origin {
        let mut whole: Option<Origin> = None;
        for item in items {
            let value = self.expr(scope, item);
            whole = Some(match whole {
                Some(before) => before.merge(&value),
                None => value,
            });
        }
        whole.unwrap_or_default()
    }

    fn path(&mut self, scope: &Scope, path: &syn::Path) -> Origin {
        let name = last_name(path);
        if let Some(ident) = path.get_ident()
            && let Some(value) = self.lookup(scope, &ident.to_string())
        {
            return value;
        }
        if self.runtime_statics.contains(&name) {
            return Origin::untrusted(format!("运行时才有内容的静态量 {name}"));
        }
        // 常量、静态量、枚举值：编译时就定了
        if name.chars().next().is_some_and(|c| c.is_uppercase()) {
            return Origin::fixed();
        }
        let callables = self.functions_named(scope, path);
        if callables.is_empty() { Origin::untrusted(format!("认不出的名字 {name}")) } else { Origin { callables, ..Origin::untrusted(format!("函数 {name}")) } }
    }

    /// 按名字找函数：带模块或类型前缀的按前缀挑；没带前缀的先看本文件，本文件没有再看全部同名的。
    fn functions_named(&self, scope: &Scope, path: &syn::Path) -> Vec<FnId> {
        let Some(all) = self.by_name.get(&last_name(path)) else { return Vec::new() };
        let qualifier = path.segments.iter().rev().nth(1).map(|s| s.ident.to_string());
        let narrowed: Vec<FnId> = match qualifier.as_deref() {
            Some("Self") => all.iter().copied().filter(|&id| self.functions[id].owner == scope.owner).collect(),
            Some("self" | "super" | "crate") | None => all.iter().copied().filter(|&id| self.functions[id].file == scope.file && self.functions[id].owner.is_none()).collect(),
            Some(prefix) => all
                .iter()
                .copied()
                .filter(|&id| {
                    let function = &self.functions[id];
                    function.owner.as_deref() == Some(prefix) || function.file.ends_with(&format!("/{prefix}.rs")) || function.file.ends_with(&format!("/{prefix}/mod.rs"))
                })
                .collect(),
        };
        match (narrowed.is_empty(), qualifier) {
            (false, _) => narrowed,
            // 写明了类型却不是自己的类型（如 String::from）：不是本项目的函数
            (true, Some(prefix)) if prefix.chars().next().is_some_and(|c| c.is_uppercase()) => Vec::new(),
            _ => all.iter().copied().filter(|&id| self.functions[id].owner.is_none()).collect(),
        }
    }

    fn closure(&mut self, scope: &mut Scope, closure: &'static syn::ExprClosure) -> Origin {
        let id = self.functions.len();
        self.functions.push(Function { name: format!("{} 里的闭包", scope.function), owner: None, file: scope.file.clone(), signature: None, body: None });
        scope.variables.push(HashMap::new());
        for (index, input) in closure.inputs.iter().enumerate() {
            self.bind(scope, input, Origin::waiting_for(Entrance::Param(id, index)));
        }
        // 闭包里的 return 只结束闭包本身
        let outer = std::mem::take(&mut scope.returned);
        let mut result = self.expr(scope, &closure.body);
        for value in std::mem::replace(&mut scope.returned, outer) {
            result = result.merge(&value);
        }
        if let syn::ReturnType::Type(_, ty) = &closure.output {
            result = narrow(result, ty, &scope.owner);
        }
        scope.variables.pop();
        self.results.insert(id, Some(result));
        Origin { callables: vec![id], ..Origin::untrusted("闭包") }
    }

    /// 把回调交给别的函数：不知道会传什么进来，参数一律按不可靠算。
    fn hand_over(&mut self, value: &Origin) {
        if !value.callables.is_empty() {
            let arguments = vec![Origin::untrusted("回调收到的参数"); 8]; // 8：比任何回调的参数个数都多
            self.calls.push(Call { targets: value.callables.clone(), arguments });
        }
    }

    /// 把 `&mut 变量` 交给别人：对方可能把别的参数写进去，来源并进这个变量。
    fn lend(&mut self, scope: &mut Scope, written: &'static Punctuated<Expr, syn::Token![,]>, arguments: &[Origin]) {
        for (index, expr) in written.iter().enumerate() {
            if matches!(expr, Expr::Reference(r) if r.mutability.is_some()) {
                let others = arguments.iter().enumerate().filter(|(i, a)| *i != index && a.callables.is_empty()).fold(Origin::fixed(), |all, (_, a)| all.merge(&a.flatten()));
                self.absorb(scope, expr, &Origin { type_name: None, ..others });
            }
        }
    }

    fn execute(&mut self, scope: &Scope, spanned: &impl Spanned, sql: Origin) {
        let place = self.place(scope, spanned);
        let sql = self.as_text(sql);
        let merged = match self.executed.remove(&place) {
            Some(before) => before.merge(&sql),
            None => sql,
        };
        self.executed.insert(place, merged);
    }

    fn function_call(&mut self, scope: &mut Scope, call: &'static syn::ExprCall) -> Origin {
        let mut arguments: Vec<Origin> = call.args.iter().map(|a| self.expr(scope, a)).collect();
        self.lend(scope, &call.args, &arguments);
        let Expr::Path(callee) = &*call.func else {
            self.expr(scope, &call.func);
            return Origin::untrusted("认不出的调用");
        };
        if let Some(name) = callee.path.get_ident()
            && let Some(local) = self.lookup(scope, &name.to_string())
        {
            return if local.callables.is_empty() { Origin::untrusted(format!("调用传进来的函数 {name}")) } else { self.call(local.callables, arguments) };
        }
        let name = last_name(&callee.path);
        let prefix = callee.path.segments.iter().rev().nth(1).map(|s| s.ident.to_string()).unwrap_or_default();
        let full = format!("{prefix}::{name}");
        if DATABASE_TYPES.contains(&prefix.as_str()) && EXECUTE_METHODS.contains(&name.as_str()) {
            let sql = arguments.get(1).cloned().unwrap_or_default();
            self.execute(scope, call, sql);
            return Origin::untrusted("数据库返回的内容");
        }
        if EMPTY_FUNCTIONS.contains(&full.as_str()) {
            return Origin::fixed().typed(Some(prefix));
        }
        if WRAP_FUNCTIONS.contains(&full.as_str()) {
            return arguments.pop().unwrap_or_default();
        }
        if NUMBER_TYPES.contains(&prefix.as_str()) {
            return Origin::fixed(); // i64::from、usize::try_from 等：结果是数字
        }
        let targets = self.functions_named(scope, &callee.path);
        if !targets.is_empty() {
            return self.call(targets, arguments);
        }
        if name == "default" && arguments.is_empty() {
            return Origin::fixed().typed(Some(prefix));
        }
        for argument in &arguments {
            self.hand_over(argument);
        }
        // Some、Ok、枚举值带内容：来源看装进去的内容
        if name.chars().next().is_some_and(|c| c.is_uppercase()) {
            return if arguments.len() == 1 { arguments.remove(0) } else { Origin { parts: arguments, ..Origin::fixed() } };
        }
        Origin::untrusted(format!("{full}() 的结果"))
    }

    fn method_call(&mut self, scope: &mut Scope, call: &'static syn::ExprMethodCall) -> Origin {
        let name = call.method.to_string();
        let method = name.as_str();
        let receiver = self.expr(scope, &call.receiver);
        let arguments: Vec<Origin> = call.args.iter().map(|a| self.expr(scope, a)).collect();
        self.lend(scope, &call.args, &arguments);
        // 本项目自己的方法：按类型找
        let own: Vec<FnId> = self.by_name.get(method).cloned().unwrap_or_default();
        let mut of_type: Vec<FnId> = Vec::new();
        let mut owner = receiver.type_name.clone();
        while let (true, Some(name)) = (of_type.is_empty(), owner) {
            of_type = own.iter().copied().filter(|&id| self.functions[id].owner.as_ref() == Some(&name)).collect();
            owner = self.derefs.get(&name).cloned();
        }
        let with_receiver = |receiver: Origin, arguments: &[Origin]| std::iter::once(receiver).chain(arguments.iter().cloned()).collect::<Vec<_>>();
        if !of_type.is_empty() {
            return self.call(of_type, with_receiver(receiver, &arguments));
        }
        if EXECUTE_METHODS.contains(&method) && !call.args.is_empty() {
            if !receiver.prepared && !is_parameter_list(&call.args[0]) {
                let sql = arguments[0].clone();
                if !sql.prepared {
                    self.execute(scope, &call.method, sql);
                }
            }
            for argument in &arguments {
                self.hand_over(argument);
            }
            return Origin { prepared: method.starts_with("prepare"), ..Origin::untrusted("数据库返回的内容") };
        }
        if NUMBER_METHODS.contains(&method) {
            arguments.iter().for_each(|a| self.hand_over(a));
            return Origin::fixed();
        }
        if method == "to_string" {
            return self.as_text(receiver);
        }
        if SAME_ORIGIN_METHODS.contains(&method) {
            arguments.iter().for_each(|a| self.hand_over(a));
            return receiver;
        }
        if COMBINE_METHODS.contains(&method) {
            return arguments.iter().fold(receiver, |all, a| all.merge(a));
        }
        if CALLBACK_METHODS.contains(&method) {
            // 回调收到的就是被调用者里的内容；不是回调的参数（map_or 的缺省值）直接并进结果
            let mut result = if matches!(method, "unwrap_or_else" | "or_else") { receiver.clone() } else { Origin::fixed() };
            for argument in arguments {
                let value = if argument.callables.is_empty() { argument } else { self.call(argument.callables, vec![receiver.clone()]) };
                result = result.merge(&value);
            }
            return result;
        }
        if APPEND_METHODS.contains(&method) {
            let added = arguments.iter().fold(Origin::fixed(), |all, a| all.merge(&a.flatten()));
            self.absorb(scope, &call.receiver, &Origin { type_name: None, ..added });
            return Origin::fixed();
        }
        if method == "enumerate" {
            return Origin { parts: vec![Origin::fixed(), receiver], ..Origin::fixed() };
        }
        if method == "zip" {
            return Origin { parts: vec![receiver, arguments.into_iter().next().unwrap_or_default()], ..Origin::fixed() };
        }
        let candidates: Vec<FnId> = own.into_iter().filter(|&id| self.functions[id].owner.is_some()).collect();
        if !candidates.is_empty() {
            return self.call(candidates, with_receiver(receiver, &arguments));
        }
        arguments.iter().for_each(|a| self.hand_over(a));
        Origin::untrusted(format!(".{method}() 的结果"))
    }

    fn macro_call(&mut self, scope: &mut Scope, mac: &'static syn::Macro) -> Origin {
        let name = last_name(&mac.path);
        if matches!(name.as_str(), "include_str" | "concat" | "stringify" | "env") {
            return Origin::fixed();
        }
        let arguments = Punctuated::<Expr, syn::Token![,]>::parse_terminated.parse2(mac.tokens.clone());
        let arguments: &'static Vec<Expr> = match (arguments, name.as_str()) {
            (Ok(list), _) => Box::leak(Box::new(list.into_iter().collect())),
            (Err(_), "vec") => match syn::parse2::<Expr>(proc_macro2::TokenStream::from(proc_macro2::TokenTree::Group(proc_macro2::Group::new(
                proc_macro2::Delimiter::Bracket,
                mac.tokens.clone(),
            )))) {
                Ok(repeat) => Box::leak(Box::new(vec![repeat])),
                Err(_) => return Origin::untrusted("认不出的 vec!"),
            },
            (Err(_), _) => {
                let (file, function) = (scope.file.clone(), scope.function.clone());
                self.reject_unreadable(&file, mac, &function);
                return Origin::untrusted(format!("{name}! 的结果"));
            }
        };
        match name.as_str() {
            "format" => self.formatted(scope, arguments),
            "write" | "writeln" => {
                let text = self.formatted(scope, &arguments[1.min(arguments.len())..]);
                if let Some(target) = arguments.first() {
                    self.absorb(scope, target, &text);
                }
                Origin::fixed()
            }
            "vec" => self.combine(scope, arguments.iter()),
            _ => {
                for argument in arguments {
                    self.expr(scope, argument);
                }
                if NO_VALUE_MACROS.contains(&name.as_str()) { Origin::fixed() } else { Origin::untrusted(format!("{name}! 的结果")) }
            }
        }
    }

    /// `format!` 的结果：每个花括号里填的都要看；没用上的参数不算。
    fn formatted(&mut self, scope: &mut Scope, arguments: &'static [Expr]) -> Origin {
        let Some(Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(template), .. })) = arguments.first() else {
            return Origin::untrusted("格式文字不是写死的");
        };
        let mut positional = Vec::new();
        let mut named = HashMap::new();
        for argument in &arguments[1..] {
            match argument {
                Expr::Assign(a) => {
                    let value = self.expr(scope, &a.right);
                    if let Expr::Path(p) = &*a.left {
                        named.insert(last_name(&p.path), value);
                    }
                }
                other => positional.push(self.expr(scope, other)),
            }
        }
        let mut whole = Origin::fixed();
        let mut next = 0;
        for hole in holes(&template.value()) {
            let value = if hole.is_empty() {
                next += 1;
                positional.get(next - 1).cloned()
            } else if let Ok(index) = hole.parse::<usize>() {
                positional.get(index).cloned()
            } else {
                named.get(&hole).cloned().or_else(|| self.lookup(scope, &hole)).or_else(|| hole.chars().next().is_some_and(char::is_uppercase).then(Origin::fixed))
            };
            let value = value.unwrap_or_else(|| Origin::untrusted("认不出的名字"));
            // 模板本身像 SQL 时才算「拼进了 SQL」：`%{}%` 这种只是在加工参数值
            let joint = looks_like_sql(&template.value()).then(|| Joint { place: self.place(scope, template), hole: if hole.is_empty() { format!("第 {next} 个 {{}}") } else { format!("{{{hole}}}") } });
            let value = self.as_text(value).joined(&joint);
            whole = whole.merge(&Origin { type_name: None, callables: Vec::new(), ..value });
        }
        whole
    }
}

/// 把结果里「第几个参数」换成实际传入的值。
fn fill_in(own: &Origin, function: FnId, arguments: &[Origin]) -> Origin {
    let mut filled = Origin { pending: BTreeSet::new(), parts: own.parts.iter().map(|p| fill_in(p, function, arguments)).collect(), ..own.clone() };
    for pending in &own.pending {
        match &pending.from {
            Entrance::Param(f, index) if *f == function => {
                if let Some(argument) = arguments.get(*index).map(|a| a.part_at(&pending.part_of)) {
                    let argument = if filled.parts.is_empty() { argument } else { argument.flatten() }.joined(&pending.joined_at);
                    let (reason, sources) = (argument.unsafe_because.clone(), argument.pending.clone());
                    filled.unsafe_because = filled.unsafe_because.or(reason);
                    filled.pending.extend(sources);
                    if filled.parts.is_empty() {
                        filled.parts = argument.parts;
                    }
                }
            }
            _ => {
                filled.pending.insert(pending.clone());
            }
        }
    }
    filled
}

/// 第一个参数是「参数值清单」而不是 SQL：预编译语句的 execute、query_row 就是这样写的。
fn is_parameter_list(expr: &Expr) -> bool {
    match expr {
        Expr::Array(_) | Expr::Tuple(_) => true,
        Expr::Reference(r) => is_parameter_list(&r.expr),
        Expr::Macro(m) => last_name(&m.mac.path) == "params",
        Expr::Call(c) => matches!(&*c.func, Expr::Path(p) if last_name(&p.path) == "params_from_iter"),
        _ => false,
    }
}

/// 文字里有没有 SQL 的关键字（按大写整词认，本项目的 SQL 关键字一律大写）。
fn looks_like_sql(text: &str) -> bool {
    const WORDS: &[&str] = &[
        "SELECT", "INSERT", "UPDATE", "DELETE", "FROM", "JOIN", "WHERE", "AND", "OR", "NOT", "IN", "LIKE", "ILIKE", "BETWEEN", "ORDER", "GROUP", "LIMIT", "OFFSET",
        "SET", "VALUES", "COPY", "CREATE", "ALTER", "DROP", "GRANT", "REVOKE", "PRAGMA", "COLLATE", "CASE", "ANY",
    ];
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').any(|word| WORDS.contains(&word))
}

/// 取格式文字里各个花括号的名字（`{}` 为空串；`{x:?}` 取 x；`{{` 是花括号本身）。
fn holes(template: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = template.chars().peekable();
    while let Some(c) = rest.next() {
        if c == '{' {
            if rest.next_if_eq(&'{').is_some() {
                continue;
            }
            let inside: String = rest.by_ref().take_while(|&c| c != '}').collect();
            found.push(inside.split(':').next().unwrap_or_default().trim().to_string());
        }
    }
    found
}
