use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
mod common;
use common::Session;
const WORKER: &str = env!("CARGO_BIN_EXE_tau-codemode-worker-scheme");

impl Session {
    fn explicit(&mut self, source: &str) {
        self.send(&format!("\0{source}"));
    }
    fn implicit(&mut self, source: &str) {
        self.send(&format!("\x01{source}"));
    }
}

fn feed(worker: &mut Session, source: &str) -> Value {
    worker.explicit(source);
    let result = worker.recv();
    assert!(result.get("result").is_some(), "{result}");
    result
}

#[test]
fn persistent_definitions_and_closed_reader() {
    let mut w = Session::start();
    assert_eq!(
        feed(
            &mut w,
            r#"; tau: {"vm_id":"main"}
 (define (add n) (lambda (x) (+ n x)))
 (define f (add 3))
 (print (map f '(1 2 3)))
 (let* ((a 4) (b (+ a 1))) (if (> b a) (* a b) 0))"#
        ),
        json!({"printed":"[4,5,6]\n","result":{"Ok":"20"}})
    );
    for source in [
        "(define f 99) (",
        "(require \"file\")",
        "(eval '(+ 1 2))",
        "(open-input-file \"file\")",
        "(set! f 1)",
        "(define kept 12) missing",
        "18446744073709551616",
        "(* 18446744073709551615 18446744073709551615)",
        "(define (loop) (loop)) (loop)",
    ] {
        assert!(
            feed(&mut w, source)["result"]["Err"].is_string(),
            "{source}"
        );
    }
    assert_eq!(feed(&mut w, "(f kept)")["result"], json!({"Ok":"15"}));
    assert!(feed(&mut w, &"'".repeat(32768))["result"]["Err"].is_string());
    assert_eq!(feed(&mut w, r#"(slice "a👾b" 1 2)"#)["result"]["Ok"], "👾");
}

#[test]
fn bound_calls_and_grouped_wait_preserve_types() {
    let mut w = Session::start();
    w.explicit(r#"(define run (import-tool "functions" "exec_command")) (signature run)"#);
    w.exchange(
        json!({"op":"import","namespace":"functions","name":"exec_command"}),
        json!({"ok":null}),
    );
    w.exchange(
        json!({"op":"signature","namespace":"functions","name":"exec_command"}),
        json!({"ok":"sig"}),
    );
    assert_eq!(w.recv()["result"]["Ok"], "sig");
    for source in [
        r#"(run 'a 1 "a" 2)"#,
        "(run 'a f)",
        "(run 'a run)",
        "(wait '(1 0))",
    ] {
        assert!(feed(&mut w, source)["result"]["Err"].is_string());
    }
    w.explicit(r#"(define a (run 'cmd "echo \"🌱\"\n" 'more (object 'v (list null #f 18446744073709551615)))) (print a) (select (list a))"#);
    w.exchange(json!({"op":"call","namespace":"functions","name":"exec_command","arguments":{"cmd":"echo \"🌱\"\n","more":{"v":[null,false,u64::MAX]}}}),json!({"ok":17}));
    w.exchange(
        json!({"op":"select","handles":[17]}),
        json!({"ok":[17,{"update":"status"}]}),
    );
    assert_eq!(
        w.recv(),
        json!({"printed":"17\n","result":{"Ok":r#"[17,{"update":"status"}]"#}})
    );
    w.explicit(r#"(map (lambda (r) (if (tool-error? r) (get r "message") (get r 'error))) (wait a 18 19))"#);
    for (handle, event) in [
        (17, json!({"result":{"error":"ordinary"}})),
        (18, json!({"error":"oops","details":[true]})),
        (19, json!({"cancelled":true})),
    ] {
        w.exchange(
            json!({"op":"peek","handle":handle}),
            json!({"ok":[true,event]}),
        );
    }
    w.exchange(
        json!({"op":"consume","handles":[17,18,19]}),
        json!({"ok":null}),
    );
    assert_eq!(
        w.recv()["result"]["Ok"],
        r#"["ordinary","oops","tool call cancelled"]"#
    );
    assert_eq!(feed(&mut w, "(wait '())")["result"]["Ok"], "[]");
    w.explicit("(wait '(20))");
    w.exchange(
        json!({"op":"wait","handle":20}),
        json!({"ok":{"result":null}}),
    );
    assert_eq!(w.recv()["result"]["Ok"], "[null]");
}

#[test]
fn wait_pauses_watchdog_interrupts_and_recovers_from_dense_events() {
    let mut w = Session::start();
    w.explicit("(try (wait 1 2 3) (lambda (e) e))");
    assert_eq!(w.recv()["host"]["handle"], 1);
    thread::sleep(Duration::from_millis(3150));
    w.reply(&json!({"ok":[true,{"result":42}]}));
    w.exchange(json!({"op":"peek","handle":2}), json!({"interrupt":true}));
    assert_eq!(w.recv()["result"]["Ok"], "KeyboardInterrupt");
    for ready_prefix in [false, true] {
        if ready_prefix {
            w.explicit("(try (wait 4 3) (lambda (e) e))");
            w.exchange(
                json!({"op":"peek","handle":4}),
                json!({"ok":[true,{"result":"prefix"}]}),
            );
        } else {
            w.explicit("(try (wait 3 4) (lambda (e) e))");
        }
        w.exchange(
            json!({"op":"peek","handle":3}),
            json!({"ok":[true,{"result":vec![0;80000]}]}),
        );
        assert!(
            w.recv()["result"]["Ok"]
                .as_str()
                .expect("caught")
                .contains("memory")
        );
    }
    w.explicit("(define reply (wait 4)) (length (get reply 'stdout))");
    w.exchange(
        json!({"op":"wait","handle":4}),
        json!({"ok":{"result":{"stdout":"x".repeat(1024*1024)}}}),
    );
    assert_eq!(w.recv()["result"]["Ok"], "1048576");
}

#[test]
fn delivery_is_staged_and_prints_are_recoverable() {
    let mut w = Session::start();
    let big = format!("(print \"{}\") (finish \"answer\")", "x".repeat(20000));
    let outcome = feed(&mut w, &big);
    assert_eq!(outcome["finish"], "answer");
    assert!(
        outcome["printed"]
            .as_str()
            .expect("text")
            .contains("_tau_last_print")
    );
    assert_eq!(
        feed(&mut w, "(length _tau_last_print)")["result"]["Ok"],
        "20001"
    );
    for source in [
        r#"(finish "a") (try (print-user "b") (lambda (e) e))"#,
        r#"(finish "a") missing"#,
        r#"(finish "a") (try (audio "key") (lambda (e) e))"#,
    ] {
        let result = feed(&mut w, source);
        assert!(result.get("finish").is_none() && result.get("print_user").is_none());
    }
    assert_eq!(feed(&mut w, r#"(print-user "note")"#)["print_user"], "note");
    w.explicit(r#"(print-image "abc" 'mode "high") (audio "def")"#);
    w.exchange(
        json!({"op":"print_image","arguments":{"key":"abc","mode":"high"}}),
        json!({"ok":"[image]"}),
    );
    w.exchange(
        json!({"op":"print_audio","arguments":{"key":"def"}}),
        json!({"ok":"[audio]"}),
    );
    assert_eq!(w.recv()["printed"], "[image][audio]");
}

#[test]
fn shared_data_have_bounded_display_and_retained_depth() {
    let mut w = Session::start();
    feed(&mut w, "(define v 1)");
    for _ in 0..128 {
        assert_eq!(feed(&mut w, "(define v (list v v))")["result"]["Ok"], "");
    }
    assert!(feed(&mut w, "v")["result"]["Err"].is_string());
    assert!(feed(&mut w, "(define v (list v v))")["result"]["Err"].is_string());
    assert_eq!(feed(&mut w, "(length v)")["result"]["Ok"], "2");
}

#[test]
fn compute_and_allocation_exhaustion_leave_the_vm_usable() {
    let mut w = Session::start();
    let result = feed(
        &mut w,
        "(define saved 41) (define (tree n) (if (= n 0) 1 (+ (tree (- n 1)) (tree (- n 1))))) (tree 26)",
    );
    assert_eq!(result["result"]["Err"], "active time limit exceeded");
    let source = format!(
        r#"(map (lambda (x) (string-append x "{}")) '({}))"#,
        "x".repeat(24000),
        r#""" "#.repeat(1600)
    );
    let result = feed(&mut w, &source);
    assert_eq!(result["result"]["Err"], "worker memory limit exceeded");
    assert_eq!(feed(&mut w, "(+ saved 1)")["result"]["Ok"], "42");
}

#[test]
fn compound_print_recovers_prefix_after_overflow() {
    let mut w = Session::start();
    w.explicit("(define x (wait 1)) (print (list x))");
    w.exchange(
        json!({"op":"wait","handle":1}),
        json!({"ok":{"result":"x".repeat(1024*1024)}}),
    );
    let outcome = w.recv();
    assert_eq!(outcome["result"]["Ok"], "");
    assert!(outcome["printed"].as_str().expect("preview").starts_with(
        "Print truncated (1048581 bytes): first 1048576 bytes only in _tau_last_print"
    ));
    assert_eq!(
        feed(&mut w, "(length _tau_last_print)")["result"]["Ok"],
        "1048576"
    );
    assert_eq!(
        feed(&mut w, "(slice _tau_last_print 0 4)")["result"]["Ok"],
        r#"["xx"#
    );
}

#[test]
fn implicit_reads_consume_once_across_aliases_and_keep_wait_explicit() {
    let mut w = Session::start();
    w.implicit(
        r#"(define f (import-tool "functions" "test"))
        (define a (f)) (define alias a) (define b (f 'handle a))
        (print (list a b)) (list b a)"#,
    );
    w.exchange(
        json!({"op":"import","namespace":"functions","name":"test"}),
        json!({"ok":null}),
    );
    for (arguments, id) in [(json!({}), 1), (json!({"handle":1}), 2)] {
        w.exchange(
            json!({"op":"call","namespace":"functions","name":"test","arguments":arguments}),
            json!({"ok":id}),
        );
    }
    assert_eq!(
        w.recv(),
        json!({"printed":"[1,2]\n","result":{"Ok":"[2,1]"}})
    );
    w.implicit("(print (get a 'x)) (display alias) (tool-error? b)");
    w.exchange(
        json!({"op":"wait","handle":1}),
        json!({"ok":{"result":{"x":7}}}),
    );
    w.exchange(
        json!({"op":"wait","handle":2}),
        json!({"ok":{"error":"oops"}}),
    );
    assert_eq!(
        w.recv(),
        json!({"printed":"7\n{\"x\":7}","result":{"Ok":"#t"},"implicit_wait":true})
    );
    assert_eq!(feed(&mut w, "alias")["result"]["Ok"], "1");
    w.implicit("(print (get b 'message)) (wait a) (select (list a b)) alias");
    w.exchange(
        json!({"op":"wait","handle":1}),
        json!({"ok":{"error":"tool result already consumed"}}),
    );
    w.exchange(json!({"op":"select","handles":[1,2]}), json!({"ok":null}));
    assert_eq!(
        w.recv(),
        json!({"printed":"oops\n","result":{"Ok":"{\"x\":7}"}})
    );
    w.implicit("(define c (f)) (try (display c) (lambda (e) e))");
    w.exchange(
        json!({"op":"call","namespace":"functions","name":"test","arguments":{}}),
        json!({"ok":3}),
    );
    w.exchange(json!({"op":"wait","handle":3}), json!({"interrupt":true}));
    let interrupted = w.recv();
    assert_eq!(interrupted["result"]["Ok"], "KeyboardInterrupt");
    assert!(interrupted.get("implicit_wait").is_none(), "{interrupted}");
    w.implicit("(try (display c) (lambda (e) e))");
    w.exchange(
        json!({"op":"wait","handle":3}),
        json!({"ok":{"result":vec![0;80000]}}),
    );
    let dense = w.recv();
    assert!(
        dense["result"]["Ok"]
            .as_str()
            .expect("caught")
            .contains("memory")
    );
    assert!(dense.get("implicit_wait").is_none());
    w.implicit("c");
    w.exchange(json!({"op":"wait","handle":3}), json!({"ok":{"result":42}}));
    assert_eq!(w.recv()["result"]["Ok"], "42");
}

#[test]
fn duplicate_wait_distinguishes_expiry_from_a_real_error_with_identical_text() {
    let mut w = Session::start();
    w.explicit("(map (lambda (v) (get v 'message)) (wait 1 1 2 2))");
    for (handle, retained) in [(1, false), (2, true)] {
        w.exchange(
            json!({"op":"peek","handle":handle}),
            json!({"ok":[retained,{"error":"outside retention window"}]}),
        );
    }
    w.exchange(json!({"op":"consume","handles":[2]}), json!({"ok":null}));
    assert_eq!(
        w.recv()["result"]["Ok"],
        r#"["outside retention window","outside retention window","outside retention window","tool result already consumed"]"#
    );
}
