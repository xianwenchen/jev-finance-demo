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
    // Read API key.
    let api_key = get_api_key()?;

    // Initialise Jev client.
    let client = Client::new(&api_key, Config::default())?;

    // Artificial test data.
    let state = "
        An imaginary company reported revenue growth of 8%.
        Its earnings per share were 12% below analyst expectations.
        Management reduced its full-year revenue guidance by 6%.
    ";

    println!("State:\n{}", state);

    // Define Choice question.
    let choice_question =
        "Classify the company's overall financial outlook.";

    let choice_options = [
        (
            "positive",
            "Positive developments outweigh negative developments.",
        ),
        (
            "mixed",
            "Positive and negative developments are both material.",
        ),
        (
            "negative",
            "Negative developments outweigh positive developments.",
        ),
    ];

    // Define Score question.
    let score_question =
        "Assess the severity of the adverse financial developments.";

    let score_levels = [
        "Minor: adverse information has limited significance.",
        "Moderate: adverse information is material but partly offset by positive information.",
        "Severe: adverse information indicates substantial deterioration.",
    ];

    // Define Noul question.
    let noul_question =
        "Does the state explicitly say that management reduced full-year revenue guidance?";

    // Print submitted questions.
    println!("\nChoice question: {}", choice_question);
    for (label, description) in &choice_options {
        println!("  {}: {}", label, description);
    }

    println!("\nScore question: {}", score_question);
    for (index, level) in score_levels.iter().enumerate() {
        println!("  {}: {}", index, level);
    }

    println!("\nNoul question: {}", noul_question);

    // Construct one request containing all three question types.
    let questions = Questions::new()
        .with(
            "outlook",
            Choice::new(choice_question, choice_options),
        )
        .with(
            "severity",
            Score::new(score_question, score_levels),
        )
        .with(
            "guidance",
            Noul::new(noul_question),
        );

    // Submit one API request.
    let response = client.ask(state, &questions)?;

    // Retrieve all three answers.
    let choice_answer = response
        .choice("outlook")
        .ok_or("Missing or invalid Choice answer")?;

    let score_answer = response
        .score("severity")
        .ok_or("Missing or invalid Score answer")?;

    let noul_answer = response
        .noul("guidance")
        .ok_or("Missing or invalid Noul answer")?;

    // Print Choice response.
    println!("\nChoice response:");
    println!("Selected: {}", choice_answer.choice);
    println!("Confidence: {:.3}", choice_answer.confidence);

    for (option, probability) in &choice_answer.probabilities {
        println!("  {}: {:.3}", option, probability);
    }

    // Print Score response.
    println!("\nScore response:");
    println!("Score: {:.3}", score_answer.score);
    println!("Confidence: {:.3}", score_answer.confidence);
    println!("Legend: {:#?}", score_answer.legend);

    println!("Level probabilities:");
    for (level, probability) in &score_answer.probabilities {
        println!("  Level {}: {:.3}", level, probability);
    }

    // Print Noul response.
    println!("\nNoul response:");
    println!("P(yes): {:.3}", noul_answer.noul);

    // Print request information.
    let usage = client.usage();

    println!("\nAPI request successful.");
    println!("Model: {}", response.model);
    println!("Requests: {}", usage.requests());
    println!("Retries: {}", usage.retries());
    println!("Input tokens: {}", usage.input_tokens());

    Ok(())
}
