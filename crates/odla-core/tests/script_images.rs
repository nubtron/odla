//! Which images a script shows. By itself, as it needs its own `ODLA_HOME`.

use odla_core::tools::{ToolCtx, builtin, lua};
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[test]
fn a_script_chooses_which_images_are_shown() {
    let (home, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // SAFETY: the only test in this process, before it starts any thread.
    unsafe { std::env::set_var("ODLA_HOME", home.path()) };
    for at in 0..30 {
        std::fs::write(dir.path().join(format!("{at}.gif")), format!("GIF89a{at}")).unwrap();
    }
    let (runtime, cancel, tools) = (lua::Runtime::default(), CancellationToken::new(), builtin(false));
    let ctx = ToolCtx { cwd: dir.path().into(), env: Default::default(), cancel: cancel.clone(), whole: true, printed: Default::default() };
    let threads = tokio::runtime::Runtime::new().unwrap();
    // What it printed, and how many images are shown.
    let run = |code: &str| {
        let output = threads.block_on(lua::run(json!({"code": code}), &tools, dir.path(), &runtime, &cancel, false, |calls| {
            futures::future::join_all(calls.into_iter().map(|call| {
                tools.iter().find(|tool| tool.spec().name == call.name).unwrap().run(call.arguments, &ctx)
            }))
        }));
        (output.text, output.images.len())
    };
    let shown = |text: &str, count| (text.to_owned(), count);

    let code = "kept = {} for i = 0, 29 do kept[i] = read(i .. '.gif') end print(kept[3].path:match('[^/\\\\]*$'))";
    assert_eq!(run(code), shown("3.gif\n[Read 30 images, but showed none: inspect(image) does]", 0));
    // Also by a later script, within a table, and each once.
    let code = "inspect('two', {a = {kept[1]}, b = kept[2]}, kept[1])";
    assert_eq!(run(code), shown("two\n{a = {[Image 1.gif]}, b = [Image 2.gif]}\n[Image 1.gif]\n", 2));
    assert_eq!(run("print('x', kept[1]) return kept[2]"), shown("x\t[Image 1.gif]\n[Image 2.gif]\n", 2));
    assert_eq!(run("print(tostring(kept[1]))"), shown("[Image 1.gif]\n", 0));
    // Where the middle of the output is cut, they are named after it. An image is not a file to read.
    let (text, count) = run("print(('x\\n'):rep(9000)) inspect(kept[1], read('2.gif')) print(('x\\n'):rep(9000))");
    assert!(count == 2 && text.len() < 13_000 && text.ends_with("x\n\n[The images, in order: [Image 1.gif], [Image 2.gif]]"), "{text}");
    // As many as there can be, also when it fails after that.
    let (text, count) = run("inspect(table.unpack(kept, 0, 20)) error('oh no')");
    assert!(count == 20 && text.contains("[Image 19.gif]\n[Image 20.gif] [Not shown: there are too many]\n[script:1: oh no]"), "{text}");
}
