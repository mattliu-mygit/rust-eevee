//! `eevee-env`: the machine's dependency stores ([`eevee_env::cli`]).

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let me = match std::env::current_exe() {
        Ok(me) => vec![me.display().to_string()],
        Err(e) => {
            eprintln!("eevee-env: can't tell where this program is: {e}");
            std::process::exit(1);
        }
    };
    let stores = match eevee_env::shared::Stores::open() {
        Ok(stores) => stores,
        Err(why) => {
            eprintln!("eevee-env: {why}");
            std::process::exit(1);
        }
    };
    std::process::exit(eevee_env::cli::run(&args, &stores, &me));
}
