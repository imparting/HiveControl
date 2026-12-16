use hive_clipboard::normalize_text;

#[test]
fn clipboard_line_endings_are_normalized_for_the_wire() {
    assert_eq!(normalize_text("a\r\nb\rc\nd"), "a\nb\nc\nd");
    assert_eq!(normalize_text("中文\r\n文本"), "中文\n文本");
}
