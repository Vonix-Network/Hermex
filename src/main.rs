use hermes_agent_rs::cli;

fn main() {
    hermes_agent_rs::brand::bridge_env_aliases();
    match cli::parse(std::env::args_os()) {
        Ok(command) => match cli::execute(command) {
            Ok(output) => print!("{output}"),
            Err(hermes_agent_rs::error::AppError::Exit { code, message }) => {
                print!("{message}");
                std::process::exit(code);
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        },
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            std::process::exit(code);
        }
    }
}
