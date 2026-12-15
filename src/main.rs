use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const PROBABILITY_TOLERANCE: f64 = 0.001;
const DATABASE_SCHEMA_VERSION: i64 = 4;
const EXPERIMENT_LABEL: &str = "integration_question_types";

struct AnswerRecord {
    question_id: String,
    question_type: String,
    question_text: String,
    configuration_json: String,
    answer_json: String,
}

struct ValidationCheck {
    name: String,
    passed: bool,
    details: String,
}

fn config_dir() -> Result<PathBuf, Box<dyn Error>> {
    let home = std::env::var_os("HOME").ok_or("HOME directory is not set")?;

    Ok(PathBuf::from(home).join(".config").join("jev-finance-demo"))
}

fn get_api_key() -> Result<String, Box<dyn Error>> {
    let path = config_dir()?.join("api-key");
    let key = fs::read_to_string(path)?;
    let key = key.trim().to_string();

    if key.is_empty() {
        return Err("API key file is empty".into());
    }

    Ok(key)
}

const DATABASE_SCHEMA_SQL: &str = r#"
CREATE TABLE test_cases (
    case_id                     TEXT NOT NULL PRIMARY KEY,
    category                    TEXT NOT NULL
                                CHECK (category IN (
                                    'news_announcement',
                                    'financial_statement',
                                    'market_indicator'
                                )),
    entity                      TEXT NOT NULL,
    reference_date              TEXT NOT NULL,
    source_name                 TEXT NOT NULL,
    source_url                  TEXT,
    source_data_json            TEXT NOT NULL
                                CHECK (json_valid(source_data_json)),
    state                       TEXT NOT NULL,
    reference_assessment_json   TEXT NOT NULL
                                CHECK (json_valid(reference_assessment_json)),
    reference_rationale         TEXT NOT NULL,
    created_at_unix_ms          INTEGER NOT NULL
);

CREATE TABLE runs (
    id                  INTEGER PRIMARY KEY,
    experiment_label    TEXT NOT NULL,
    case_id             TEXT,
    started_at_unix_ms  INTEGER NOT NULL,
    finished_at_unix_ms INTEGER,
    api_elapsed_ms      INTEGER,
    app_elapsed_ms      INTEGER,
    status              TEXT NOT NULL
                        CHECK (status IN (
                            'in_progress',
                            'success',
                            'validation_failed',
                            'api_error'
                        )),
    model               TEXT,
    state               TEXT NOT NULL,
    questions_json      TEXT NOT NULL,
    request_count       INTEGER,
    retry_count         INTEGER,
    input_tokens        INTEGER,
    output_tokens       INTEGER,
    error_message       TEXT,
    FOREIGN KEY (case_id)
        REFERENCES test_cases(case_id)
        ON UPDATE CASCADE
        ON DELETE RESTRICT
);

CREATE TABLE answers (
    id                  INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL,
    question_id         TEXT NOT NULL,
    question_type       TEXT NOT NULL
                        CHECK (question_type IN ('Choice', 'Score', 'Noul')),
    question_text       TEXT NOT NULL,
    configuration_json  TEXT NOT NULL,
    answer_json         TEXT NOT NULL,
    FOREIGN KEY (run_id) REFERENCES runs(id) ON DELETE CASCADE,
    UNIQUE (run_id, question_id)
);

CREATE TABLE validation_checks (
    id          INTEGER PRIMARY KEY,
    run_id      INTEGER NOT NULL,
    check_name  TEXT NOT NULL,
    passed      INTEGER NOT NULL CHECK (passed IN (0, 1)),
    details     TEXT NOT NULL,
    FOREIGN KEY (run_id) REFERENCES runs(id) ON DELETE CASCADE,
    UNIQUE (run_id, check_name)
);

CREATE INDEX idx_runs_case_id ON runs(case_id);
CREATE INDEX idx_runs_status ON runs(status);
CREATE INDEX idx_answers_run_id ON answers(run_id);
CREATE INDEX idx_validation_run_id ON validation_checks(run_id);
"#;

fn open_existing_database(path: &Path) -> Result<Connection, Box<dyn Error>> {
    // Inspect the schema version through a read-only connection. An outdated
    // database is rejected before it is ever opened for writing.
    let check_connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;

    let schema_version: i64 =
        check_connection.pragma_query_value(None, "user_version", |row| row.get(0))?;

    if schema_version != DATABASE_SCHEMA_VERSION {
        return Err(format!(
            "Database schema version {} found; version {} is required. \
             This application does not migrate existing databases. \
             Apply the appropriate manual SQL patch, then run the application again.",
            schema_version, DATABASE_SCHEMA_VERSION
        )
        .into());
    }

    drop(check_connection);

    // The schema version is correct. Open the database for normal use without
    // executing any CREATE, ALTER, DROP, or other schema statements.
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;

    connection.pragma_update(None, "foreign_keys", "ON")?;

    // Enforce private permissions only after the existing schema is accepted.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }

    Ok(connection)
}

fn create_new_database(path: &Path) -> Result<Connection, Box<dyn Error>> {
    // The file was atomically created with create_new(true), so it did not
    // exist before this function was called. Initialise the complete schema
    // and schema version in one transaction.
    let creation_result = (|| -> Result<Connection, Box<dyn Error>> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }

        let mut connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;

        let transaction = connection.transaction()?;
        transaction.execute_batch(DATABASE_SCHEMA_SQL)?;
        transaction.execute_batch(&format!(
            "PRAGMA user_version = {};",
            DATABASE_SCHEMA_VERSION
        ))?;
        transaction.commit()?;

        connection.pragma_update(None, "foreign_keys", "ON")?;

        Ok(connection)
    })();

    if creation_result.is_err() {
        // Do not leave a partially initialised file that would be mistaken
        // for an existing database on the next run.
        let _ = fs::remove_file(path);
    }

    creation_result
}

fn open_database() -> Result<(Connection, PathBuf), Box<dyn Error>> {
    let directory = config_dir()?;
    fs::create_dir_all(&directory)?;

    // The directory also contains the API key, so keep it private.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    }

    let path = directory.join("experiments.sqlite3");

    // create_new(true) atomically distinguishes a new database from an
    // existing file. It never opens or truncates an existing database.
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let connection = match options.open(&path) {
        Ok(file) => {
            drop(file);
            create_new_database(&path)?
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => open_existing_database(&path)?,
        Err(error) => return Err(error.into()),
    };

    Ok((connection, path))
}

fn now_unix_ms() -> Result<i64, Box<dyn Error>> {
    let duration = SystemTime::now().duration_since(UNIX_EPOCH)?;
    Ok(i64::try_from(duration.as_millis())?)
}

fn insert_run(
    connection: &Connection,
    experiment_label: &str,
    started_at_unix_ms: i64,
    state: &str,
    questions_json: &str,
) -> Result<i64, Box<dyn Error>> {
    connection.execute(
        "INSERT INTO runs (
            experiment_label,
            started_at_unix_ms,
            status,
            state,
            questions_json
        ) VALUES (?1, ?2, 'in_progress', ?3, ?4)",
        params![experiment_label, started_at_unix_ms, state, questions_json],
    )?;

    Ok(connection.last_insert_rowid())
}

fn finish_run(
    connection: &mut Connection,
    run_id: i64,
    status: &str,
    finished_at_unix_ms: i64,
    api_elapsed_ms: i64,
    model: Option<&str>,
    request_count: i64,
    retry_count: i64,
    input_tokens: i64,
    error_message: Option<&str>,
    answers: &[AnswerRecord],
    checks: &[ValidationCheck],
) -> Result<(), Box<dyn Error>> {
    let transaction = connection.transaction()?;

    transaction.execute(
        "UPDATE runs SET
            status = ?1,
            finished_at_unix_ms = ?2,
            api_elapsed_ms = ?3,
            model = ?4,
            request_count = ?5,
            retry_count = ?6,
            input_tokens = ?7,
            error_message = ?8
         WHERE id = ?9",
        params![
            status,
            finished_at_unix_ms,
            api_elapsed_ms,
            model,
            request_count,
            retry_count,
            input_tokens,
            error_message,
            run_id
        ],
    )?;

    for answer in answers {
        transaction.execute(
            "INSERT INTO answers (
                run_id,
                question_id,
                question_type,
                question_text,
                configuration_json,
                answer_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                run_id,
                answer.question_id,
                answer.question_type,
                answer.question_text,
                answer.configuration_json,
                answer.answer_json
            ],
        )?;
    }

    for check in checks {
        transaction.execute(
            "INSERT INTO validation_checks (
                run_id,
                check_name,
                passed,
                details
            ) VALUES (?1, ?2, ?3, ?4)",
            params![
                run_id,
                check.name,
                if check.passed { 1_i64 } else { 0_i64 },
                check.details
            ],
        )?;
    }

    transaction.commit()?;
    Ok(())
}

fn record_app_elapsed(
    connection: &Connection,
    run_id: i64,
    app_timer: &Instant,
) -> Result<i64, Box<dyn Error>> {
    // Measure after the main run/answer/validation transaction has committed.
    // The final UPDATE and terminal output are consequently not included.
    let app_elapsed_ms = i64::try_from(app_timer.elapsed().as_millis())?;

    connection.execute(
        "UPDATE runs SET app_elapsed_ms = ?1 WHERE id = ?2",
        params![app_elapsed_ms, run_id],
    )?;

    Ok(app_elapsed_ms)
}

fn valid_probability(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

fn valid_distribution(values: impl IntoIterator<Item = f64>, expected_count: usize) -> bool {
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

fn add_check(
    checks: &mut Vec<ValidationCheck>,
    name: &str,
    passed: bool,
    details: impl Into<String>,
) {
    println!("[{}] {}", if passed { "PASS" } else { "FAIL" }, name);

    checks.push(ValidationCheck {
        name: name.to_string(),
        passed,
        details: details.into(),
    });
}

fn main() -> Result<(), Box<dyn Error>> {
    use typesafe_jev::{Choice, Client, Config, Noul, Questions, Score};

    // Measure application execution from entry into main().
    let app_timer = Instant::now();
    let app_started_at_unix_ms = now_unix_ms()?;

    // Read the API key and open the local experiment database.
    let api_key = get_api_key()?;
    let (mut connection, database_path) = open_database()?;

    println!("Database: {}", database_path.display());

    // Initialise Jev client.
    let client = Client::new(&api_key, Config::default())?;

    // Artificial test data.
    let state = "An imaginary company reported revenue growth of 8%.\n\
Its earnings per share were 12% below analyst expectations.\n\
Management reduced its full-year revenue guidance by 6%.";

    println!("\nState:\n{}", state);

    // Define Choice question and alternatives.
    let choice_question = "Classify the company's overall financial outlook.";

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

    // Define Score question and ordered levels.
    let score_question = "Assess the severity of the adverse financial developments.";

    let score_levels = [
        "Minor: adverse information has limited significance.",
        "Moderate: adverse information is material but partly offset by positive information.",
        "Severe: adverse information indicates substantial deterioration.",
    ];

    // Define Noul question.
    let noul_question =
        "Does the state explicitly say that management reduced full-year revenue guidance?";

    // Keep the submitted question definitions for the experiment record.
    let choice_config = json!({
        "alternatives": choice_options.iter().map(|(label, description)| {
            json!({ "label": label, "description": description })
        }).collect::<Vec<Value>>()
    });

    let score_config = json!({
        "levels": score_levels.iter().enumerate().map(|(index, description)| {
            json!({ "level": index, "description": description })
        }).collect::<Vec<Value>>()
    });

    let noul_config = json!({});

    let questions_json = json!([
        {
            "question_id": "outlook",
            "question_type": "Choice",
            "question_text": choice_question,
            "configuration": choice_config
        },
        {
            "question_id": "severity",
            "question_type": "Score",
            "question_text": score_question,
            "configuration": score_config
        },
        {
            "question_id": "guidance",
            "question_type": "Noul",
            "question_text": noul_question,
            "configuration": noul_config
        }
    ]);

    let questions_json_text = serde_json::to_string(&questions_json)?;

    // Construct one request containing all three question types.
    let questions = Questions::new()
        .with("outlook", Choice::new(choice_question, choice_options))
        .with("severity", Score::new(score_question, score_levels))
        .with("guidance", Noul::new(noul_question));

    println!("\nChoice question: {}", choice_question);
    for (label, description) in &choice_options {
        println!("  {}: {}", label, description);
    }

    println!("\nScore question: {}", score_question);
    for (index, level) in score_levels.iter().enumerate() {
        println!("  {}: {}", index, level);
    }

    println!("\nNoul question: {}", noul_question);

    // Store the attempt before contacting the API. An interrupted process
    // will therefore leave a run marked as 'in_progress'.
    let started_at_unix_ms = app_started_at_unix_ms;
    let run_id = insert_run(
        &connection,
        EXPERIMENT_LABEL,
        started_at_unix_ms,
        state,
        &questions_json_text,
    )?;

    let request_timer = Instant::now();
    let response_result = client.ask(state, &questions);
    let api_elapsed_ms = i64::try_from(request_timer.elapsed().as_millis())?;

    // Record API failures as well as successful responses.
    let response = match response_result {
        Ok(response) => response,
        Err(error) => {
            let error_message = error.to_string();
            let usage = client.usage();

            finish_run(
                &mut connection,
                run_id,
                "api_error",
                now_unix_ms()?,
                api_elapsed_ms,
                None,
                usage.requests() as i64,
                usage.retries() as i64,
                usage.input_tokens() as i64,
                Some(&error_message),
                &[],
                &[],
            )?;

            let app_elapsed_ms = record_app_elapsed(&connection, run_id, &app_timer)?;
            eprintln!("Application elapsed time: {} ms", app_elapsed_ms);

            return Err(format!("Jev API request failed: {}", error_message).into());
        }
    };

    println!("\nModel: {}", response.model);

    // Retrieve all three answers and validate that each is present.
    let choice_answer_option = response.choice("outlook");
    let score_answer_option = response.score("severity");
    let noul_answer_option = response.noul("guidance");

    let mut checks = Vec::new();

    add_check(
        &mut checks,
        "Model identifier is present",
        !response.model.trim().is_empty(),
        format!("model={}", response.model),
    );
    add_check(
        &mut checks,
        "Choice answer is present",
        choice_answer_option.is_some(),
        "Expected question identifier: outlook",
    );
    add_check(
        &mut checks,
        "Score answer is present",
        score_answer_option.is_some(),
        "Expected question identifier: severity",
    );
    add_check(
        &mut checks,
        "Noul answer is present",
        noul_answer_option.is_some(),
        "Expected question identifier: guidance",
    );

    if choice_answer_option.is_none()
        || score_answer_option.is_none()
        || noul_answer_option.is_none()
    {
        let usage = client.usage();
        let error_message = "One or more requested answers were missing";

        finish_run(
            &mut connection,
            run_id,
            "validation_failed",
            now_unix_ms()?,
            api_elapsed_ms,
            Some(&response.model),
            usage.requests() as i64,
            usage.retries() as i64,
            usage.input_tokens() as i64,
            Some(error_message),
            &[],
            &checks,
        )?;

        let app_elapsed_ms = record_app_elapsed(&connection, run_id, &app_timer)?;
        eprintln!("Application elapsed time: {} ms", app_elapsed_ms);

        return Err(error_message.into());
    }

    let choice_answer = choice_answer_option.expect("checked above");
    let score_answer = score_answer_option.expect("checked above");
    let noul_answer = noul_answer_option.expect("checked above");

    // Print the returned answers.
    println!("\nChoice response:");
    println!("Selected: {}", choice_answer.choice);
    println!("Confidence: {:.3}", choice_answer.confidence);
    for (alternative, probability) in &choice_answer.probabilities {
        println!("  {}: {:.3}", alternative, probability);
    }

    println!("\nScore response:");
    println!("Score: {:.3}", score_answer.score);
    println!("Confidence: {:.3}", score_answer.confidence);
    println!("Legend: {:#?}", score_answer.legend);
    println!("Level probabilities:");
    for (level, probability) in &score_answer.probabilities {
        println!("  Level {}: {:.3}", level, probability);
    }

    println!("\nNoul response:");
    println!("P(yes): {:.3}", noul_answer.noul);

    // Application-side validation.
    println!("\nResponse validation:");

    // Choice: check alternatives, keys, distribution, selected maximum,
    // and confidence.
    let choice_selected_valid = choice_options
        .iter()
        .any(|(label, _)| *label == choice_answer.choice);

    add_check(
        &mut checks,
        "Choice selection belongs to the defined alternatives",
        choice_selected_valid,
        format!("selected={}", choice_answer.choice),
    );

    let choice_keys_valid = choice_answer.probabilities.len() == choice_options.len()
        && choice_options
            .iter()
            .all(|(label, _)| choice_answer.probabilities.contains_key(*label));

    let choice_distribution_valid = choice_keys_valid
        && valid_distribution(
            choice_answer.probabilities.values().copied(),
            choice_options.len(),
        );

    let choice_sum: f64 = choice_answer.probabilities.values().sum();
    add_check(
        &mut checks,
        "Choice probabilities are complete and sum to approximately one",
        choice_distribution_valid,
        format!(
            "count={}, sum={:.6}",
            choice_answer.probabilities.len(),
            choice_sum
        ),
    );

    let choice_selected_is_highest = choice_answer
        .probabilities
        .get(&choice_answer.choice)
        .map(|selected_probability| {
            let maximum = choice_answer
                .probabilities
                .values()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            (maximum - selected_probability).abs() <= PROBABILITY_TOLERANCE
        })
        .unwrap_or(false);

    add_check(
        &mut checks,
        "Selected Choice has the highest probability",
        choice_selected_is_highest,
        "Selected alternative probability compared with the maximum",
    );

    add_check(
        &mut checks,
        "Choice confidence is between zero and one",
        valid_probability(choice_answer.confidence),
        format!("confidence={:.6}", choice_answer.confidence),
    );

    // Score: check scale coverage, range, distribution, and confidence.
    let score_level_keys_valid = score_answer.legend.len() == score_levels.len()
        && score_answer.probabilities.len() == score_levels.len()
        && (0..score_levels.len()).all(|index| {
            let expected_key = index.to_string();
            score_answer
                .legend
                .keys()
                .any(|key| key.to_string() == expected_key)
                && score_answer
                    .probabilities
                    .keys()
                    .any(|key| key.to_string() == expected_key)
        });

    add_check(
        &mut checks,
        "Score legend and probabilities cover all defined levels",
        score_level_keys_valid,
        format!(
            "legend_levels={}, probability_levels={}, expected_levels={}",
            score_answer.legend.len(),
            score_answer.probabilities.len(),
            score_levels.len()
        ),
    );

    let maximum_score = (score_levels.len() - 1) as f64;
    let score_value_valid = score_answer.score.is_finite()
        && score_answer.score >= 0.0
        && score_answer.score <= maximum_score;

    add_check(
        &mut checks,
        "Score is within the defined scale",
        score_value_valid,
        format!(
            "score={:.6}, allowed_range=0..={:.1}",
            score_answer.score, maximum_score
        ),
    );

    let score_distribution_valid = score_level_keys_valid
        && valid_distribution(
            score_answer.probabilities.values().copied(),
            score_levels.len(),
        );

    let score_sum: f64 = score_answer.probabilities.values().sum();
    add_check(
        &mut checks,
        "Score probabilities are complete and sum to approximately one",
        score_distribution_valid,
        format!(
            "count={}, sum={:.6}",
            score_answer.probabilities.len(),
            score_sum
        ),
    );

    add_check(
        &mut checks,
        "Score confidence is between zero and one",
        valid_probability(score_answer.confidence),
        format!("confidence={:.6}", score_answer.confidence),
    );

    // Noul: check probability bounds.
    add_check(
        &mut checks,
        "Noul probability is between zero and one",
        valid_probability(noul_answer.noul),
        format!("probability={:.6}", noul_answer.noul),
    );

    // Prepare structured answer records for SQLite.
    let choice_probabilities: Vec<Value> = choice_answer
        .probabilities
        .iter()
        .map(|(alternative, probability)| {
            json!({
                "alternative": alternative,
                "probability": probability
            })
        })
        .collect();

    let score_probabilities: Vec<Value> = score_answer
        .probabilities
        .iter()
        .map(|(level, probability)| {
            json!({
                "level": level.to_string(),
                "probability": probability
            })
        })
        .collect();

    let choice_answer_json = json!({
        "selected": choice_answer.choice.to_string(),
        "confidence": choice_answer.confidence,
        "probabilities": choice_probabilities
    });

    let score_answer_json = json!({
        "score": score_answer.score,
        "confidence": score_answer.confidence,
        "probabilities": score_probabilities
    });

    let noul_answer_json = json!({
        "probability": noul_answer.noul
    });

    let answers = vec![
        AnswerRecord {
            question_id: "outlook".to_string(),
            question_type: "Choice".to_string(),
            question_text: choice_question.to_string(),
            configuration_json: choice_config.to_string(),
            answer_json: choice_answer_json.to_string(),
        },
        AnswerRecord {
            question_id: "severity".to_string(),
            question_type: "Score".to_string(),
            question_text: score_question.to_string(),
            configuration_json: score_config.to_string(),
            answer_json: score_answer_json.to_string(),
        },
        AnswerRecord {
            question_id: "guidance".to_string(),
            question_type: "Noul".to_string(),
            question_text: noul_question.to_string(),
            configuration_json: noul_config.to_string(),
            answer_json: noul_answer_json.to_string(),
        },
    ];

    let validation_passed = checks.iter().all(|check| check.passed);
    let status = if validation_passed {
        "success"
    } else {
        "validation_failed"
    };

    let usage = client.usage();
    let error_message = if validation_passed {
        None
    } else {
        Some("One or more application-side validation checks failed")
    };

    finish_run(
        &mut connection,
        run_id,
        status,
        now_unix_ms()?,
        api_elapsed_ms,
        Some(&response.model),
        usage.requests() as i64,
        usage.retries() as i64,
        usage.input_tokens() as i64,
        error_message,
        &answers,
        &checks,
    )?;

    let app_elapsed_ms = record_app_elapsed(&connection, run_id, &app_timer)?;

    if !validation_passed {
        return Err("One or more response validation checks failed".into());
    }

    println!("\nStructural validation: PASSED");
    println!("\nAPI request successful.");
    println!("Model: {}", response.model);
    println!("Requests: {}", usage.requests());
    println!("Retries: {}", usage.retries());
    println!("Input tokens: {}", usage.input_tokens());
    println!("API call elapsed time: {} ms", api_elapsed_ms);
    println!("Application elapsed time: {} ms", app_elapsed_ms);
    println!("Database run ID: {}", run_id);

    Ok(())
}
