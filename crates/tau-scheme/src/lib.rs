//! A small, immutable Scheme subset. No ambient primitives, imports, macros,
//! continuations or evaluation of data as source. The caller supplies resource
//! checks, hard process limits and the entire host-call surface.
use std::collections::BTreeMap;
use std::rc::Rc;

mod primitives;
mod reader;
mod value;

use value::Node;
pub use value::Value;

/// Recoverable language or host error.
pub type Eval<T> = Result<T, String>;
type Locals = BTreeMap<Rc<str>, Value>;

/// The only effects available to interpreted code.
pub trait Host {
    /// Check active time and allocation headroom.
    fn checkpoint(&self) -> Eval<()>;
    /// Read a direct operand at a result-consuming site.
    fn read_result(&mut self, value: &Value) -> Eval<Value> {
        Ok(value.clone())
    }
    /// Invoke one explicitly registered host primitive.
    fn call(&mut self, name: &str, args: &[Value]) -> Eval<Value>;
    /// Reauthorize and invoke a previously imported binding.
    fn invoke(&mut self, namespace: &str, name: &str, args: &[Value]) -> Eval<Value>;
}

/// Persistent top-level bindings. Lambdas capture only immutable locals,
/// resolving globals at call time so recursive definitions cannot form cycles.
pub struct Vm {
    globals: Locals,
}

impl Vm {
    /// Start a session with pure primitives plus the given host names.
    pub fn new(host_names: &'static [&'static str]) -> Self {
        let globals = primitives::NAMES
            .iter()
            .chain(host_names)
            .map(|&n| (Rc::from(n), Value::new(Node::Primitive(n))))
            .collect();
        Self { globals }
    }
    /// Publish a value directly, without constructing source.
    pub fn bind(&mut self, name: &str, value: Value) {
        self.globals.insert(Rc::from(name), value);
    }
    /// Evaluate forms left to right, keeping definitions completed before
    /// errors.
    pub fn feed(&mut self, source: &str, host: &mut dyn Host) -> Eval<Value> {
        let forms = reader::read(source)?;
        let mut result = Value::void();
        for form in &forms {
            let mut turn = Turn {
                vm: self,
                host,
                depth: 0,
            };
            let locals = Locals::new();
            if let Ok([op, target, body @ ..]) = form.items()
                && op.symbol() == Ok("define")
            {
                let (name, value) = match (target.items(), body) {
                    (Ok([name, params @ ..]), _) => {
                        (name.symbol()?, lambda(params, body, &locals)?)
                    }
                    (_, [expr]) => (target.symbol()?, turn.eval(expr, &locals)?),
                    _ => return Err("expected (define name expression)".into()),
                };
                host.checkpoint()?;
                self.bind(name, value);
                result = Value::void();
            } else {
                result = turn.eval(form, &locals)?;
            }
        }
        host.checkpoint()?;
        host.read_result(&result)
    }
}

fn lambda(params: &[Value], body: &[Value], locals: &Locals) -> Eval<Value> {
    if body.is_empty() {
        return Err("expected a lambda body".into());
    }
    let mut parameters = Vec::new();
    let mut unique = std::collections::BTreeSet::new();
    for param in params {
        let name = param.symbol()?;
        if !unique.insert(name) {
            return Err("duplicate parameter".into());
        }
        parameters.push(name.into());
    }
    Ok(Value::new(Node::Lambda {
        depth: value::depth(locals.values().chain(body))?,
        parameters,
        body: body.into(),
        locals: locals.clone(),
    }))
}

struct Turn<'a> {
    vm: &'a Vm,
    host: &'a mut dyn Host,
    depth: usize,
}

impl Value {
    fn truth(&self) -> bool {
        !matches!(self.0.as_ref(), Node::Bool(false))
    }
}

impl Turn<'_> {
    // Count both expression descent and higher-order callbacks, including
    // primitive-to-primitive recursion via map/filter.
    fn nested(&mut self, f: impl FnOnce(&mut Self) -> Eval<Value>) -> Eval<Value> {
        self.host.checkpoint()?;
        if self.depth >= 128 {
            return Err("recursion limit exceeded".into());
        }
        self.depth += 1;
        let result = f(self);
        self.depth -= 1;
        result
    }
    fn eval(&mut self, v: &Value, env: &Locals) -> Eval<Value> {
        match v.0.as_ref() {
            Node::Symbol(s) => env
                .get(s.as_str())
                .or_else(|| self.vm.globals.get(s.as_str()))
                .cloned()
                .ok_or_else(|| format!("unbound: {s}")),
            Node::List(_, forms) => self.nested(|turn| turn.application(forms, env)),
            _ => Ok(v.clone()),
        }
    }
    fn sequence(&mut self, body: &[Value], env: &Locals) -> Eval<Value> {
        let mut result = Value::void();
        for v in body {
            result = self.eval(v, env)?;
        }
        Ok(result)
    }
    fn application(&mut self, forms: &[Value], env: &Locals) -> Eval<Value> {
        let Some((head, args)) = forms.split_first() else {
            return Err("empty application".into());
        };
        match (head.symbol().unwrap_or_default(), args) {
            ("quote", [data]) => Ok(data.clone()),
            ("begin", _) => self.sequence(args, env),
            ("lambda", [params, body @ ..]) => lambda(params.items()?, body, env),
            ("if", [test, yes, no]) => {
                let branch = if self.eval(test, env)?.truth() {
                    yes
                } else {
                    no
                };
                self.eval(branch, env)
            }
            (op @ ("and" | "or"), _) => {
                let mut result = Value::new(Node::Bool(op == "and"));
                for v in args {
                    result = self.eval(v, env)?;
                    if result.truth() != (op == "and") {
                        break;
                    }
                }
                Ok(result)
            }
            ("let*", [bindings, body @ ..]) => {
                let mut local = env.clone();
                for pair in bindings.items()? {
                    let [name, expr] = pair.items()? else {
                        return Err("expected (name expression)".into());
                    };
                    let key = name.symbol()?;
                    let value = self.eval(expr, &local)?;
                    local.insert(Rc::from(key), value);
                }
                self.sequence(body, &local)
            }
            ("try", [expr, handler]) => match self.eval(expr, env) {
                Ok(v) => Ok(v),
                Err(message) => {
                    let handler = self.eval(handler, env)?;
                    self.apply(&handler, &[Value::string(message)])
                }
            },
            ("define" | "lambda" | "try" | "let*" | "quote" | "if", _) => {
                Err("invalid special form (define only at top level)".into())
            }
            _ => {
                let f = self.eval(head, env)?;
                let args = args
                    .iter()
                    .map(|v| self.eval(v, env))
                    .collect::<Eval<Vec<_>>>()?;
                self.apply(&f, &args)
            }
        }
    }
    fn apply(&mut self, f: &Value, args: &[Value]) -> Eval<Value> {
        self.nested(|turn| match f.0.as_ref() {
            Node::Lambda {
                parameters,
                body,
                locals,
                ..
            } => {
                if parameters.len() != args.len() {
                    return Err("wrong lambda arity".into());
                }
                let mut local = locals.clone();
                for (name, arg) in parameters.iter().zip(args) {
                    local.insert(Rc::from(name.as_str()), arg.clone());
                }
                turn.sequence(body, &local)
            }
            Node::Primitive(name @ ("map" | "filter")) => {
                let [function, list] = args else {
                    return Err("expected function and list".into());
                };
                let mut output = vec![];
                for item in list.items()? {
                    let value = turn.apply(function, std::slice::from_ref(item))?;
                    if *name == "map" {
                        output.push(value)
                    } else if value.truth() {
                        output.push(item.clone())
                    }
                }
                Value::list(output)
            }
            Node::Primitive(name) if primitives::NAMES.contains(name) => {
                primitives::run(name, args, turn.host)
            }
            Node::Primitive(name) => turn.host.call(name, args),
            Node::Tool(ns, name) => turn.host.invoke(ns, name, args),
            _ => Err("not callable".into()),
        })
    }
}
