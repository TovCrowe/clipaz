mod config;

fn main() {
    let cfg = config::Config::default();
    println!("{:#?}", cfg);
    println!("validate: {:?}", cfg.validate());
}

