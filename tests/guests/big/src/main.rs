//! Uses enough of regex, serde_json and syn that most of their code is kept,
//! so the component is large (compile-time measurements only).
fn main() {
    let re = regex::Regex::new(r"(?P<word>\p{L}+)-(?P<num>\d+)").unwrap();
    let words: Vec<String> = re
        .captures_iter("alpha-1 beta-22 gamma-333")
        .map(|c| format!("{}{}", &c["word"], &c["num"]))
        .collect();
    let json: serde_json::Value =
        serde_json::from_str(r#"{"a":[1,2,{"b":"c"}],"d":true}"#).unwrap();
    let file: syn::File =
        syn::parse_str("fn add(a: u32, b: u32) -> u32 { a + b } struct S<T>(T);").unwrap();
    println!("{} words, {} json keys, {} items", words.len(), json.as_object().unwrap().len(), file.items.len());
    println!("{:?}", file.items.first().map(|i| format!("{i:?}").len()));
}
