use hermes_agent_rs::cli;

fn main() {
    hermes_agent_rs::brand::bridge_env_aliases();
    match cli::parse(std::env::args_os()) {
        Ok(command) => match cli::execute(command) {
            Ok(output) => {
                print!("{output}");
                hermes_agent_rs::logging::flush_global();
            }
            Err(hermes_agent_rs::error::AppError::Exit { code, message }) => {
                print!("{message}");
                hermes_agent_rs::logging::flush_global();
                std::process::exit(code);
            }
            Err(error) => {
                hermes_agent_rs::logging::flush_global();
                eprintln!("{error}");
                std::process::exit(1);
            }
        },
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            hermes_agent_rs::logging::flush_global();
            std::process::exit(code);
        }
    }
}
