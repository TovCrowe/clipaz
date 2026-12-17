use clipaz::config::Config;

fn main() {
    let cfg = Config::default();
    println!("{:#?}", cfg);
    println!("validate: {:?}", cfg.validate());
}
