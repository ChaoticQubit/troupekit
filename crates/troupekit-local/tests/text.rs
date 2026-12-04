use crate::text_src::Gen;
use troupekit_local::Flow;

fn stops() -> Vec<String> {
    vec!["END".to_string()]
}

#[test]
fn incomplete_utf8_survives_an_invalid_byte() {
    let stops: Vec<String> = Vec::new();
    let mut r#gen = Gen::new(&stops);
    let mut seen = String::new();
    let mut on = |s: &str| {
        seen.push_str(s);
        Flow::Continue
    };
    assert_eq!(r#gen.push(&[0xff, 0xe2], &mut on), Flow::Continue);
    assert_eq!(r#gen.push(&[0x82, 0xac], &mut on), Flow::Continue);
    assert_eq!(r#gen.finish(&mut on), Flow::Continue);
    assert_eq!(r#gen.into_text(), "\u{fffd}\u{20ac}");
    assert_eq!(seen, "\u{fffd}\u{20ac}");
}

#[test]
fn callback_stop_leaves_held_text_out() {
    let stops = stops();
    let mut r#gen = Gen::new(&stops);
    let mut seen = String::new();
    let flow = r#gen.push(b"hello", &mut |s: &str| {
        seen.push_str(s);
        Flow::Stop
    });
    assert_eq!(flow, Flow::Stop);
    assert_eq!(seen, "hel");
    assert_eq!(r#gen.into_text(), "hel");
}

#[test]
fn callback_stop_on_the_last_flush_is_reported() {
    let stops = stops();
    let mut r#gen = Gen::new(&stops);
    let mut on = |_: &str| Flow::Stop;
    assert_eq!(r#gen.push(b"hi", &mut on), Flow::Continue);
    assert_eq!(r#gen.finish(&mut on), Flow::Stop);
    assert_eq!(r#gen.into_text(), "hi");
}
