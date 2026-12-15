use typesafe_jev::{
    Choice, Client, Config, Noul, Questions, Score,
};

use std::error::Error;
use std::fs;
use std::io;
use std::path::PathBuf;

const PROBABILITY_TOLERANCE: f64 = 0.001;

fn get_api_key() -> Result<String, Box<dyn Error>> {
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

// Check whether a value is a valid probability.
fn valid_probability(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

// Check whether a probability distribution is complete
// and sums to approximately one.
fn valid_distribution(
    values: impl IntoIterator<Item = f64>,
    expected_count: usize,
) -> bool {
    let values: Vec<f64> = values.into_iter().collect();

    if values.len() != expected_count {
        return false;
    }

    if !values.iter().all(|&value| valid_probability(value)) {
        return false;
    }

    let sum: f64 = values.iter().sum();

    (sum - 1.0).abs() <= PROBABILITY_TOLERANCE
}

// Print a validation result and record failures.
fn record_check(
    name: &str,
    passed: bool,
    failures: &mut Vec<String>,
) {
    if passed {
        println!("[PASS] {}", name);
    } else {
        println!("[FAIL] {}", name);
        failures.push(name.to_string());
    }
}

fn main() -> Result<(), Box<dyn Error>> {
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

    // Construct the request.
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

    // Submit one API request.
    let response = client.ask(state, &questions)?;

    // Retrieve answers.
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

    // Begin application-side validation.
    println!("\nResponse validation:");

    let mut failures = Vec::new();

    // 1. Check model identification.
    record_check(
        "Model identifier is present",
        !response.model.trim().is_empty(),
        &mut failures,
    );

    // 2. Check Choice selection.
    let choice_selected_valid = choice_options
        .iter()
        .any(|(label, _)| *label == choice_answer.choice);

    record_check(
        "Choice selection belongs to the defined alternatives",
        choice_selected_valid,
        &mut failures,
    );

    // 3. Check Choice probabilities.
    let choice_keys_valid =
        choice_answer.probabilities.len() == choice_options.len()
        && choice_options.iter().all(|(label, _)| {
            choice_answer.probabilities.contains_key(*label)
        });

    let choice_distribution_valid = choice_keys_valid
        && valid_distribution(
            choice_answer.probabilities.values().copied(),
            choice_options.len(),
        );

    record_check(
        "Choice probabilities are complete and sum to approximately one",
        choice_distribution_valid,
        &mut failures,
    );

    // 4. Check whether the selected Choice has the highest probability.
    let choice_selected_is_highest = choice_answer
        .probabilities
        .get(&choice_answer.choice)
        .map(|selected_probability| {
            let maximum = choice_answer
                .probabilities
                .values()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);

            (maximum - selected_probability).abs()
                <= PROBABILITY_TOLERANCE
        })
        .unwrap_or(false);

    record_check(
        "Selected Choice has the highest probability",
        choice_selected_is_highest,
        &mut failures,
    );

    // 5. Check Choice confidence.
    record_check(
        "Choice confidence is between zero and one",
        valid_probability(choice_answer.confidence),
        &mut failures,
    );

    // 6. Check Score level identifiers.
    let score_level_keys_valid =
        score_answer.legend.len() == score_levels.len()
        && score_answer.probabilities.len() == score_levels.len()
        && (0..score_levels.len()).all(|index| {
            let expected_key = index.to_string();

            score_answer.legend.keys().any(|key| {
                key.to_string() == expected_key
            })
            && score_answer.probabilities.keys().any(|key| {
                key.to_string() == expected_key
            })
        });

    record_check(
        "Score legend and probabilities cover all defined levels",
        score_level_keys_valid,
        &mut failures,
    );

    // 7. Check Score value.
    let maximum_score = (score_levels.len() - 1) as f64;

    let score_value_valid =
        score_answer.score.is_finite()
        && score_answer.score >= 0.0
        && score_answer.score <= maximum_score;

    record_check(
        "Score is within the defined scale",
        score_value_valid,
        &mut failures,
    );

    // 8. Check Score probabilities.
    let score_distribution_valid = score_level_keys_valid
        && valid_distribution(
            score_answer.probabilities.values().copied(),
            score_levels.len(),
        );

    record_check(
        "Score probabilities are complete and sum to approximately one",
        score_distribution_valid,
        &mut failures,
    );

    // 9. Check Score confidence.
    record_check(
        "Score confidence is between zero and one",
        valid_probability(score_answer.confidence),
        &mut failures,
    );

    // 10. Check Noul probability.
    record_check(
        "Noul probability is between zero and one",
        valid_probability(noul_answer.noul),
        &mut failures,
    );

    // Report final validation result.
    if failures.is_empty() {
        println!("\nStructural validation: PASSED");
    } else {
        println!("\nStructural validation: FAILED");
        println!("Failed checks:");

        for failure in &failures {
            println!("  - {}", failure);
        }

        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "One or more response validation checks failed",
        ).into());
    }

    // Report API usage.
    let usage = client.usage();

    println!("\nAPI request successful.");
    println!("Model: {}", response.model);
    println!("Requests: {}", usage.requests());
    println!("Retries: {}", usage.retries());
    println!("Input tokens: {}", usage.input_tokens());

    Ok(())
}
