use typesafe_jev::{
    Choice, Client, Config, Noul, Questions, Score,
};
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
    let api_key = get_api_key()?;

    let client = Client::new(&api_key, Config::default())?;

    let state = r#"
        Revenue increased by 8%.
        Earnings per share missed analyst expectations by 12%.
        Management reduced annual revenue guidance by 6%.
    "#;

    let questions = Questions::new()
        .with(
            "outlook",
            Choice::new(
                "Classify the company's financial outlook.",
                [
                    ("positive", "Predominantly positive"),
                    ("mixed", "Mixed developments"),
                    ("negative", "Predominantly negative"),
                ],
            ),
        )
        .with(
            "severity",
            Score::new(
                "Assess the severity of the financial deterioration.",
                ["Minor", "Moderate", "Severe"],
            ),
        )
        .with(
            "guidance",
            Noul::new(
                "Does the announcement explicitly report a reduction in revenue guidance?",
            ),
        );

    let response = client.ask(state, &questions)?;

    println!("Model: {}", response.model);

    println!("{:#?}", response.choice("outlook"));
    println!("{:#?}", response.score("severity"));
    println!("{:#?}", response.noul("guidance"));

    println!(
        "Input tokens: {}",
        client.usage().input_tokens()
    );

    Ok(())
}
