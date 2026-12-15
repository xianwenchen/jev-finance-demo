use typesafe_jev::{Client, Config, Noul, Questions};
use std::fs;
use std::path::PathBuf;

fn get_api_key() -> Result<String, Box<dyn std::error::Error>> {
    let home = std::env::var_os("HOME")
        .ok_or("HOME directory is not set")?;

    let path = PathBuf::from(home)
        .join(".config/jev-finance-demo/api-key");

    let key = fs::read_to_string(path)?;
    let key = key.trim().to_string();

    if key.is_empty() {
        return Err("API key file is empty".into());
    }

    Ok(key)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Read API key.
    let api_key = get_api_key()?;

    // Initialise Jev client.
    let client = Client::new(&api_key, Config::default())?;

    // Minimal test data.
    let state = "This is a connection test.";
    println!("State: {}", state);

    // One simple test question.
    let question =
	"Does the state describe a connection test?";

    let questions = Questions::new()
	.with(
	    "connection_test",
	    Noul::new(question),
	);

    // Print the submitted question.
    println!("Question: {}", question);

    // Send request to Jev.
    let response = client.ask(state, &questions)?;

    // Check if the response was ok.
    let answer = response
	.noul("connection_test")
	.ok_or("Jev response did not contain the expected answer")?;

    // Print the response.
    println!("Response: P(yes) = {:.3}", answer.noul);

    // Report successful communication.
    println!("Jev API request successful.");
    println!("Model: {}", response.model);

    let usage = client.usage();

    println!("Requests: {}", usage.requests());
    println!("Input tokens: {}", usage.input_tokens());

    Ok(())
}
