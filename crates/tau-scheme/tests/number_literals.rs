use serde_json::json;
use tau_scheme::{Eval, Host, Value, Vm};

struct NoHost;

impl Host for NoHost {
    fn checkpoint(&self) -> Eval<()> {
        Ok(())
    }

    fn call(&mut self, name: &str, _: &[Value]) -> Eval<Value> {
        panic!("unexpected host call: {name}")
    }

    fn invoke(&mut self, namespace: &str, name: &str, _: &[Value]) -> Eval<Value> {
        panic!("unexpected host invocation: {namespace}/{name}")
    }
}

#[test]
fn positive_number_literals_accept_exactly_one_leading_plus() {
    let mut vm = Vm::new(&[]);
    let mut host = NoHost;
    for (source, expected) in [("+1", json!(1)), ("+1.5", json!(1.5)), ("+1e5", json!(1e5))] {
        let result = vm.feed(source, &mut host).expect("valid numeric literal");
        assert_eq!(
            serde_json::to_value(result).expect("serializable number"),
            expected,
            "{source}"
        );
    }
    for source in ["+-1.5", "++1.5"] {
        assert_eq!(
            vm.feed(source, &mut host).err().as_deref(),
            Some("invalid finite JSON number"),
            "{source}"
        );
    }
}
