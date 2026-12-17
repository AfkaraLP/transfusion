mod ast;
mod lexer;
mod parser;
use std::env;
fn main() {
    let args: Vec<String> = env::args().collect();
    let mut ok = 0; let mut bad = 0;
    for f in &args[1..] {
        let src = std::fs::read(f).unwrap();
        match parser::parse_source(f, &src) {
            Ok(_) => ok += 1,
            Err(e) => { bad += 1; println!("{}", e); }
        }
    }
    println!("ok={} bad={}", ok, bad);
}
