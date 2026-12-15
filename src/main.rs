use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::env;
use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use typesafe_jev::{Choice, Client, Config, Noul, Questions, Score};

const PROBABILITY_TOLERANCE: f64 = 0.001;
const DATABASE_SCHEMA_VERSION: i64 = 4;
const EXPERIMENT_LABEL: &str = "financial_case_execution";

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

#[derive(Debug)]
enum QuestionKind {
    Choice { options: Vec<(String, String)> },
    Score { levels: Vec<String> },
    Noul { yes: Option<String>, no: Option<String> },
}

#[derive(Debug)]
struct CaseQuestion {
    id: String,
    question_type: String,
    text: String,
    configuration: Value,
    kind: QuestionKind,
}

#[derive(Debug)]
struct TestCase {
    case_id: String,
    category: String,
    entity: String,
    reference_date: String,
    source_name: String,
    source_url: Option<String>,
    source_data: Value,
    state: String,
    reference_assessment: Value,
    reference_rationale: String,
    questions: Vec<CaseQuestion>,
}

fn config_dir() -> Result<PathBuf, Box<dyn Error>> {
    let home = env::var_os("HOME").ok_or("HOME directory is not set")?;
    Ok(PathBuf::from(home).join(".config").join("jev-finance-demo"))
}

fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data")
}

fn get_api_key() -> Result<String, Box<dyn Error>> {
    let path = config_dir()?.join("api-key");
    let key = fs::read_to_string(path)?.trim().to_string();
    if key.is_empty() {
        return Err("API key file is empty".into());
    }
    Ok(key)
}

// Complete schema for creating a new database. Existing databases are only
// checked for the expected version; this application never migrates them.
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
    source_data_json            TEXT NOT NULL CHECK (json_valid(source_data_json)),
    state                       TEXT NOT NULL,
    reference_assessment_json   TEXT NOT NULL CHECK (json_valid(reference_assessment_json)),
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
    status              TEXT NOT NULL CHECK (status IN (
                            'in_progress', 'success', 'validation_failed', 'api_error'
                        )),
    model               TEXT,
    state               TEXT NOT NULL,
    questions_json      TEXT NOT NULL,
    request_count       INTEGER,
    retry_count         INTEGER,
    input_tokens        INTEGER,
    output_tokens       INTEGER,
    error_message       TEXT,
    FOREIGN KEY (case_id) REFERENCES test_cases(case_id)
        ON UPDATE CASCADE ON DELETE RESTRICT
);

CREATE TABLE answers (
    id                  INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL,
    question_id         TEXT NOT NULL,
    question_type       TEXT NOT NULL CHECK (question_type IN ('Choice', 'Score', 'Noul')),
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
    let check_connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let schema_version: i64 =
        check_connection.pragma_query_value(None, "user_version", |row| row.get(0))?;

    if schema_version != DATABASE_SCHEMA_VERSION {
        return Err(format!(
            "Database schema version {} found; version {} is required. Apply the appropriate manual SQL patch.",
            schema_version, DATABASE_SCHEMA_VERSION
        ).into());
    }
    drop(check_connection);

    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.pragma_update(None, "foreign_keys", "ON")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(connection)
}

fn create_new_database(path: &Path) -> Result<Connection, Box<dyn Error>> {
    let result = (|| -> Result<Connection, Box<dyn Error>> {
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
        transaction.execute_batch(&format!("PRAGMA user_version = {};", DATABASE_SCHEMA_VERSION))?;
        transaction.commit()?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        Ok(connection)
    })();

    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

fn open_database() -> Result<(Connection, PathBuf), Box<dyn Error>> {
    let directory = config_dir()?;
    fs::create_dir_all(&directory)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    }

    let path = directory.join("experiments.sqlite3");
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

fn required_string<'a>(value: &'a Value, field: &str) -> Result<&'a str, Box<dyn Error>> {
    let text = value.get(field).and_then(Value::as_str)
        .ok_or_else(|| format!("Missing or invalid string field: {}", field))?;
    if text.trim().is_empty() {
        return Err(format!("Field '{}' must not be empty", field).into());
    }
    Ok(text)
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| {
        b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
    })
}

fn valid_iso_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes.iter().enumerate().all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return false;
    }

    let year = match date[0..4].parse::<u32>() { Ok(v) => v, Err(_) => return false };
    let month = match date[5..7].parse::<u32>() { Ok(v) => v, Err(_) => return false };
    let day = match date[8..10].parse::<u32>() { Ok(v) => v, Err(_) => return false };

    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };

    day >= 1 && day <= days_in_month
}

fn optional_criteria_string(
    criteria: Option<&Value>,
    key: &str,
    question_id: &str,
) -> Result<Option<String>, Box<dyn Error>> {
    match criteria.and_then(|value| value.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
        _ => Err(format!("Noul question '{}' has invalid criteria field '{}'", question_id, key).into()),
    }
}

fn parse_question(value: &Value, seen_ids: &mut HashSet<String>) -> Result<CaseQuestion, Box<dyn Error>> {
    let id = required_string(value, "id")?.to_string();
    if !valid_identifier(&id) {
        return Err(format!("Invalid question id '{}': use letters, numbers, '-' or '_'", id).into());
    }
    if !seen_ids.insert(id.clone()) {
        return Err(format!("Duplicate question id: {}", id).into());
    }

    let question_type = required_string(value, "type")?.to_ascii_lowercase();
    let text = required_string(value, "text")?.to_string();

    let mut config = value.as_object().ok_or("Each question must be a JSON object")?.clone();
    config.remove("id");
    config.remove("type");
    config.remove("text");
    let configuration = Value::Object(config);

    let kind = match question_type.as_str() {
        "choice" => {
            let raw = value.get("options").and_then(Value::as_array)
                .ok_or_else(|| format!("Choice question '{}' requires an options array", id))?;
            if !(2..=255).contains(&raw.len()) {
                return Err(format!("Choice question '{}' must have 2 to 255 options", id).into());
            }
            let mut labels = HashSet::new();
            let mut options = Vec::with_capacity(raw.len());
            for option in raw {
                let label = required_string(option, "label")?.to_string();
                let description = required_string(option, "description")?.to_string();
                if !labels.insert(label.clone()) {
                    return Err(format!("Choice question '{}' has duplicate label '{}'", id, label).into());
                }
                options.push((label, description));
            }
            QuestionKind::Choice { options }
        }
        "score" => {
            let raw = value.get("levels").and_then(Value::as_array)
                .ok_or_else(|| format!("Score question '{}' requires a levels array", id))?;
            if !(2..=10).contains(&raw.len()) {
                return Err(format!("Score question '{}' must have 2 to 10 levels", id).into());
            }
            let mut levels = Vec::with_capacity(raw.len());
            for level in raw {
                let description = level.as_str().filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| format!("Score question '{}' has an empty or invalid level", id))?;
                levels.push(description.to_string());
            }
            QuestionKind::Score { levels }
        }
        "noul" => {
            let criteria = value.get("criteria");
            if let Some(criteria_value) = criteria {
                if !criteria_value.is_object() {
                    return Err(format!("Noul question '{}' criteria must be a JSON object", id).into());
                }
            }
            QuestionKind::Noul {
                yes: optional_criteria_string(criteria, "yes", &id)?,
                no: optional_criteria_string(criteria, "no", &id)?,
            }
        }
        other => return Err(format!("Unsupported question type '{}' in question '{}'", other, id).into()),
    };

    Ok(CaseQuestion { id, question_type, text, configuration, kind })
}

fn load_case(case_id: &str) -> Result<TestCase, Box<dyn Error>> {
    if !valid_identifier(case_id) {
        return Err("Case ID may contain only letters, numbers, '-' and '_'".into());
    }

    let path = data_dir().join(format!("{}.json", case_id));
    let contents = fs::read_to_string(&path)
        .map_err(|error| format!("Cannot read case file '{}': {}", path.display(), error))?;
    let value: Value = serde_json::from_str(&contents)
        .map_err(|error| format!("Invalid JSON in '{}': {}", path.display(), error))?;

    let parsed_id = required_string(&value, "case_id")?.to_string();
    if parsed_id != case_id {
        return Err(format!("Case ID in file '{}' does not match requested ID '{}'", parsed_id, case_id).into());
    }

    let category = required_string(&value, "category")?.to_string();
    if !matches!(category.as_str(), "news_announcement" | "financial_statement" | "market_indicator") {
        return Err(format!("Unsupported case category: {}", category).into());
    }

    let reference_date = required_string(&value, "reference_date")?.to_string();
    if !valid_iso_date(&reference_date) {
        return Err("reference_date must be a valid calendar date in YYYY-MM-DD format".into());
    }

    let source_url = match value.get("source_url") {
        None | Some(Value::Null) => None,
        Some(Value::String(url)) if !url.trim().is_empty() => Some(url.clone()),
        _ => return Err("source_url must be a non-empty string or null".into()),
    };

    let source_data = value.get("source_data")
        .filter(|v| v.is_object() || v.is_array()).cloned()
        .ok_or("source_data must be a JSON object or array")?;
    let reference_assessment = value.get("reference_assessment")
        .filter(|v| v.is_object() || v.is_array()).cloned()
        .ok_or("reference_assessment must be a JSON object or array")?;

    let raw_questions = value.get("questions").and_then(Value::as_array)
        .ok_or("Case must contain a questions array")?;
    if raw_questions.is_empty() {
        return Err("A case must contain at least one question".into());
    }

    let mut seen_ids = HashSet::new();
    let mut questions = Vec::with_capacity(raw_questions.len());
    for question in raw_questions {
        questions.push(parse_question(question, &mut seen_ids)?);
    }

    Ok(TestCase {
        case_id: parsed_id,
        category,
        entity: required_string(&value, "entity")?.to_string(),
        reference_date,
        source_name: required_string(&value, "source_name")?.to_string(),
        source_url,
        source_data,
        state: required_string(&value, "state")?.to_string(),
        reference_assessment,
        reference_rationale: required_string(&value, "reference_rationale")?.to_string(),
        questions,
    })
}

fn discover_case_ids() -> Result<Vec<String>, Box<dyn Error>> {
    let directory = data_dir();
    if !directory.is_dir() {
        return Ok(Vec::new());
    }

    let mut ids = Vec::new();
    for entry in fs::read_dir(&directory)? {
        let path = entry?.path();

        // Only regular JSON files directly inside data/ are cases.
        if !path.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }

        let Some(stem) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };

        // Underscore-prefixed files are templates or supporting files.
        if stem.starts_with('_') {
            continue;
        }

        ids.push(stem.to_string());
    }

    ids.sort();
    Ok(ids)
}

fn list_cases() -> Result<(), Box<dyn Error>> {
    let directory = data_dir();
    if !directory.is_dir() {
        println!("No data directory found: {}", directory.display());
        return Ok(());
    }

    let ids = discover_case_ids()?;
    if ids.is_empty() {
        println!("No case files found in {}", directory.display());
    } else {
        println!("Available cases in {}:", directory.display());
        for id in ids {
            println!("  {}", id);
        }
    }
    Ok(())
}

fn build_questions(case: &TestCase) -> Questions {
    let mut questions = Questions::new();
    for question in &case.questions {
        match &question.kind {
            QuestionKind::Choice { options } => {
                let _ = questions.insert(question.id.clone(), Choice::new(question.text.clone(), options.clone()));
            }
            QuestionKind::Score { levels } => {
                let _ = questions.insert(question.id.clone(), Score::new(question.text.clone(), levels.clone()));
            }
            QuestionKind::Noul { yes, no } => {
                let mut noul = Noul::new(question.text.clone());
                if let Some(description) = yes { noul = noul.yes(description.clone()); }
                if let Some(description) = no { noul = noul.no(description.clone()); }
                let _ = questions.insert(question.id.clone(), noul);
            }
        }
    }
    questions
}

fn print_case(case: &TestCase) {
    println!("Case: {}", case.case_id);
    println!("Category: {}", case.category);
    println!("Entity: {}", case.entity);
    println!("Reference date: {}", case.reference_date);
    println!("Source: {}", case.source_name);
    if let Some(url) = &case.source_url { println!("Source URL: {}", url); }

    println!("\nState:\n{}", case.state);
    println!("\nQuestions:");
    for question in &case.questions {
        println!("  [{}] {} ({})", question.id, question.text, question.question_type);
        match &question.kind {
            QuestionKind::Choice { options } => {
                for (label, description) in options { println!("      {}: {}", label, description); }
            }
            QuestionKind::Score { levels } => {
                for (index, description) in levels.iter().enumerate() { println!("      {}: {}", index, description); }
            }
            QuestionKind::Noul { yes, no } => {
                if let Some(description) = yes { println!("      Yes: {}", description); }
                if let Some(description) = no { println!("      No: {}", description); }
            }
        }
    }
}

fn now_unix_ms() -> Result<i64, Box<dyn Error>> {
    let duration = SystemTime::now().duration_since(UNIX_EPOCH)?;
    Ok(i64::try_from(duration.as_millis())?)
}

fn ensure_case_registered(
    connection: &Connection,
    case: &TestCase,
    questions_json: &str,
) -> Result<(), Box<dyn Error>> {
    let source_data_json = serde_json::to_string(&case.source_data)?;
    let reference_json = serde_json::to_string(&case.reference_assessment)?;

    let existing = connection.query_row(
        "SELECT category, entity, reference_date, source_name, source_url,
                source_data_json, state, reference_assessment_json, reference_rationale
         FROM test_cases WHERE case_id = ?1",
        params![case.case_id],
        |row| Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
            row.get::<_, String>(3)?, row.get::<_, Option<String>>(4)?, row.get::<_, String>(5)?,
            row.get::<_, String>(6)?, row.get::<_, String>(7)?, row.get::<_, String>(8)?,
        )),
    ).optional()?;

    if let Some((category, entity, reference_date, source_name, source_url,
                 old_source_data, state, old_reference, rationale)) = existing {
        let old_source_data: Value = serde_json::from_str(&old_source_data)?;
        let old_reference: Value = serde_json::from_str(&old_reference)?;
        let unchanged = category == case.category
            && entity == case.entity
            && reference_date == case.reference_date
            && source_name == case.source_name
            && source_url == case.source_url
            && old_source_data == case.source_data
            && state == case.state
            && old_reference == case.reference_assessment
            && rationale == case.reference_rationale;
        if !unchanged {
            return Err(format!(
                "Case '{}' differs from the snapshot already stored in SQLite. Use a new case ID for a revised case.",
                case.case_id
            ).into());
        }

        // Keep question definitions fixed after the first recorded execution.
        // Repeated runs of the same case must use the same questions.
        let previous_questions: Option<String> = connection.query_row(
            "SELECT questions_json FROM runs WHERE case_id = ?1 ORDER BY id LIMIT 1",
            params![case.case_id],
            |row| row.get(0),
        ).optional()?;
        if let Some(previous_questions) = previous_questions {
            let previous_value: Value = serde_json::from_str(&previous_questions)?;
            let current_value: Value = serde_json::from_str(questions_json)?;
            if previous_value != current_value {
                return Err(format!(
                    "Question definitions for case '{}' differ from its first recorded run. Use a new case ID for a revised question set.",
                    case.case_id
                ).into());
            }
        }
        return Ok(());
    }

    connection.execute(
        "INSERT INTO test_cases (
            case_id, category, entity, reference_date, source_name, source_url,
            source_data_json, state, reference_assessment_json,
            reference_rationale, created_at_unix_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            case.case_id, case.category, case.entity, case.reference_date,
            case.source_name, case.source_url, source_data_json, case.state,
            reference_json, case.reference_rationale, now_unix_ms()?
        ],
    )?;
    Ok(())
}

fn insert_run(
    connection: &Connection,
    case_id: &str,
    started_at_unix_ms: i64,
    state: &str,
    questions_json: &str,
) -> Result<i64, Box<dyn Error>> {
    connection.execute(
        "INSERT INTO runs (
            experiment_label, case_id, started_at_unix_ms, status, state, questions_json
         ) VALUES (?1, ?2, ?3, 'in_progress', ?4, ?5)",
        params![EXPERIMENT_LABEL, case_id, started_at_unix_ms, state, questions_json],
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
    output_tokens: i64,
    error_message: Option<&str>,
    answers: &[AnswerRecord],
    checks: &[ValidationCheck],
) -> Result<(), Box<dyn Error>> {
    let transaction = connection.transaction()?;
    transaction.execute(
        "UPDATE runs SET status = ?1, finished_at_unix_ms = ?2, api_elapsed_ms = ?3,
            model = ?4, request_count = ?5, retry_count = ?6, input_tokens = ?7,
            output_tokens = ?8, error_message = ?9 WHERE id = ?10",
        params![status, finished_at_unix_ms, api_elapsed_ms, model, request_count,
            retry_count, input_tokens, output_tokens, error_message, run_id],
    )?;

    for answer in answers {
        transaction.execute(
            "INSERT INTO answers (run_id, question_id, question_type, question_text,
                configuration_json, answer_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![run_id, answer.question_id, answer.question_type, answer.question_text,
                answer.configuration_json, answer.answer_json],
        )?;
    }
    for check in checks {
        transaction.execute(
            "INSERT INTO validation_checks (run_id, check_name, passed, details)
             VALUES (?1, ?2, ?3, ?4)",
            params![run_id, check.name, if check.passed { 1_i64 } else { 0_i64 }, check.details],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

fn record_app_elapsed(connection: &Connection, run_id: i64, timer: &Instant) -> Result<i64, Box<dyn Error>> {
    let elapsed = i64::try_from(timer.elapsed().as_millis())?;
    connection.execute("UPDATE runs SET app_elapsed_ms = ?1 WHERE id = ?2", params![elapsed, run_id])?;
    Ok(elapsed)
}

fn valid_probability(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

fn valid_distribution(values: impl IntoIterator<Item = f64>, expected_count: usize) -> bool {
    let values: Vec<f64> = values.into_iter().collect();
    if values.len() != expected_count || !values.iter().all(|value| valid_probability(*value)) {
        return false;
    }
    (values.iter().sum::<f64>() - 1.0).abs() <= PROBABILITY_TOLERANCE
}

fn add_check(checks: &mut Vec<ValidationCheck>, name: String, passed: bool, details: String) {
    println!("[{}] {}", if passed { "PASS" } else { "FAIL" }, name);
    checks.push(ValidationCheck { name, passed, details });
}

fn evaluate_and_record_answers(
    case: &TestCase,
    response: &typesafe_jev::Response,
) -> (Vec<AnswerRecord>, Vec<ValidationCheck>) {
    let mut answers = Vec::new();
    let mut checks = Vec::new();

    add_check(&mut checks, "Model identifier is present".to_string(),
        !response.model.trim().is_empty(), format!("model={}", response.model));

    for question in &case.questions {
        let present_name = format!("{}: answer is present and has the expected type", question.id);
        match &question.kind {
            QuestionKind::Choice { options } => {
                let Some(answer) = response.choice(&question.id) else {
                    add_check(&mut checks, present_name, false, "Choice answer missing or has wrong type".to_string());
                    continue;
                };
                add_check(&mut checks, present_name, true, "Choice answer received".to_string());

                let labels: HashSet<&str> = options.iter().map(|(label, _)| label.as_str()).collect();
                add_check(&mut checks, format!("{}: selected alternative is defined", question.id),
                    labels.contains(answer.choice.as_str()), format!("selected={}", answer.choice));

                let keys_valid = answer.probabilities.len() == options.len()
                    && options.iter().all(|(label, _)| answer.probabilities.contains_key(label));
                let dist_valid = keys_valid && valid_distribution(answer.probabilities.values().copied(), options.len());
                add_check(&mut checks, format!("{}: probabilities are complete and sum to approximately one", question.id),
                    dist_valid, format!("count={}, sum={:.6}", answer.probabilities.len(), answer.probabilities.values().sum::<f64>()));

                let selected_is_highest = answer.probabilities.get(&answer.choice).map(|selected| {
                    let max = answer.probabilities.values().copied().fold(f64::NEG_INFINITY, f64::max);
                    (max - selected).abs() <= PROBABILITY_TOLERANCE
                }).unwrap_or(false);
                add_check(&mut checks, format!("{}: selected alternative has the highest probability", question.id),
                    selected_is_highest, "Selected probability compared with maximum probability".to_string());
                add_check(&mut checks, format!("{}: confidence is between zero and one", question.id),
                    valid_probability(answer.confidence), format!("confidence={:.6}", answer.confidence));

                let probabilities: Vec<Value> = answer.probabilities.iter()
                    .map(|(label, probability)| json!({"alternative": label, "probability": probability}))
                    .collect();
                let answer_json = json!({"selected": answer.choice, "confidence": answer.confidence, "probabilities": probabilities});
                answers.push(AnswerRecord {
                    question_id: question.id.clone(), question_type: "Choice".to_string(),
                    question_text: question.text.clone(), configuration_json: question.configuration.to_string(),
                    answer_json: answer_json.to_string(),
                });

                println!("\nChoice response [{}]: {} (confidence {:.3})", question.id, answer.choice, answer.confidence);
                for (label, probability) in &answer.probabilities { println!("  {}: {:.3}", label, probability); }
            }
            QuestionKind::Score { levels } => {
                let Some(answer) = response.score(&question.id) else {
                    add_check(&mut checks, present_name, false, "Score answer missing or has wrong type".to_string());
                    continue;
                };
                add_check(&mut checks, present_name, true, "Score answer received".to_string());

                let expected: HashSet<String> = (0..levels.len()).map(|i| i.to_string()).collect();
                let legend_keys: HashSet<String> = answer.legend.keys().map(ToString::to_string).collect();
                let prob_keys: HashSet<String> = answer.probabilities.keys().map(ToString::to_string).collect();
                let levels_valid = legend_keys == expected && prob_keys == expected;
                add_check(&mut checks, format!("{}: legend and probabilities cover all levels", question.id),
                    levels_valid, format!("legend={}, probabilities={}, expected={}", answer.legend.len(), answer.probabilities.len(), levels.len()));

                let max_score = (levels.len() - 1) as f64;
                let score_valid = answer.score.is_finite() && answer.score >= 0.0 && answer.score <= max_score;
                add_check(&mut checks, format!("{}: score is within the defined scale", question.id),
                    score_valid, format!("score={:.6}, range=0..={:.1}", answer.score, max_score));

                let dist_valid = levels_valid && valid_distribution(answer.probabilities.values().copied(), levels.len());
                add_check(&mut checks, format!("{}: probabilities are complete and sum to approximately one", question.id),
                    dist_valid, format!("count={}, sum={:.6}", answer.probabilities.len(), answer.probabilities.values().sum::<f64>()));
                add_check(&mut checks, format!("{}: confidence is between zero and one", question.id),
                    valid_probability(answer.confidence), format!("confidence={:.6}", answer.confidence));

                let probabilities: Vec<Value> = answer.probabilities.iter()
                    .map(|(level, probability)| json!({"level": level.to_string(), "probability": probability}))
                    .collect();
                let answer_json = json!({"score": answer.score, "confidence": answer.confidence, "probabilities": probabilities});
                answers.push(AnswerRecord {
                    question_id: question.id.clone(), question_type: "Score".to_string(),
                    question_text: question.text.clone(), configuration_json: question.configuration.to_string(),
                    answer_json: answer_json.to_string(),
                });

                println!("\nScore response [{}]: {:.3} (confidence {:.3})", question.id, answer.score, answer.confidence);
                for (level, probability) in &answer.probabilities { println!("  Level {}: {:.3}", level, probability); }
            }
            QuestionKind::Noul { .. } => {
                let Some(answer) = response.noul(&question.id) else {
                    add_check(&mut checks, present_name, false, "Noul answer missing or has wrong type".to_string());
                    continue;
                };
                add_check(&mut checks, present_name, true, "Noul answer received".to_string());
                add_check(&mut checks, format!("{}: probability is between zero and one", question.id),
                    valid_probability(answer.noul), format!("probability={:.6}", answer.noul));

                answers.push(AnswerRecord {
                    question_id: question.id.clone(), question_type: "Noul".to_string(),
                    question_text: question.text.clone(), configuration_json: question.configuration.to_string(),
                    answer_json: json!({"probability": answer.noul}).to_string(),
                });
                println!("\nNoul response [{}]: P(yes) = {:.3}", question.id, answer.noul);
            }
        }
    }
    (answers, checks)
}

fn print_usage() {
    println!("jev-finance-demo");
    println!("\nUsage:");
    println!("  jev-finance-demo CASE_ID");
    println!("  jev-finance-demo --list");
    println!("  jev-finance-demo --all");
    println!("\nCase files are read from the project's data/ directory as CASE_ID.json.");
    println!("Only regular .json files directly inside data/ are considered.");
    println!("Files whose names start with '_' are excluded from --list and --all.");
    println!("The --all option runs cases sequentially in filename order.");
    println!("Example: cargo run --release -- N01");
    println!("         cargo run --release -- --list");
    println!("         cargo run --release -- --all");
}

fn run_case(case_id: &str) -> Result<(), Box<dyn Error>> {
    let app_timer = Instant::now();
    let app_started_at_unix_ms = now_unix_ms()?;
    let case = load_case(case_id)?;
    print_case(&case);

    let api_key = get_api_key()?;
    let (mut connection, database_path) = open_database()?;
    println!("\nDatabase: {}", database_path.display());

    // Construct the client before registering the case or inserting a run, so
    // a local credential/configuration error leaves no experimental record.
    let client = Client::new(&api_key, Config::default())?;

    let questions = build_questions(&case);
    let questions_json_value = Value::Array(case.questions.iter().map(|question| json!({
        "id": question.id,
        "type": question.question_type,
        "text": question.text,
        "configuration": question.configuration
    })).collect::<Vec<Value>>());
    let questions_json = serde_json::to_string(&questions_json_value)?;

    // JSON case files are the source of truth. SQLite stores an immutable
    // snapshot when the case is first executed.
    ensure_case_registered(&connection, &case, &questions_json)?;
    let run_id = insert_run(&connection, &case.case_id, app_started_at_unix_ms, &case.state, &questions_json)?;

    let api_timer = Instant::now();
    let response_result = client.ask(&case.state, &questions);
    let api_elapsed_ms = i64::try_from(api_timer.elapsed().as_millis())?;

    let response = match response_result {
        Ok(response) => response,
        Err(error) => {
            let message = error.to_string();
            let usage = client.usage();
            finish_run(&mut connection, run_id, "api_error", now_unix_ms()?, api_elapsed_ms,
                None, usage.requests() as i64, usage.retries() as i64,
                usage.input_tokens() as i64, usage.output_tokens() as i64,
                Some(&message), &[], &[])?;
            let app_elapsed_ms = record_app_elapsed(&connection, run_id, &app_timer)?;
            eprintln!("Application elapsed time: {} ms", app_elapsed_ms);
            return Err(format!("Jev API request failed: {}", message).into());
        }
    };

    println!("\nModel: {}", response.model);
    let (answers, checks) = evaluate_and_record_answers(&case, &response);
    let valid = checks.iter().all(|check| check.passed);
    let status = if valid { "success" } else { "validation_failed" };
    let error_message = if valid { None } else { Some("One or more response validation checks failed") };
    let usage = client.usage();

    finish_run(&mut connection, run_id, status, now_unix_ms()?, api_elapsed_ms,
        Some(&response.model), usage.requests() as i64, usage.retries() as i64,
        usage.input_tokens() as i64, usage.output_tokens() as i64,
        error_message, &answers, &checks)?;
    let app_elapsed_ms = record_app_elapsed(&connection, run_id, &app_timer)?;

    println!("\nResponse validation: {}", if valid { "PASSED" } else { "FAILED" });
    println!("API requests: {}", usage.requests());
    println!("Retries: {}", usage.retries());
    println!("Input tokens: {}", usage.input_tokens());
    println!("Output tokens: {}", usage.output_tokens());
    println!("API call elapsed time: {} ms", api_elapsed_ms);
    println!("Application elapsed time: {} ms", app_elapsed_ms);
    println!("Database run ID: {}", run_id);

    if !valid { return Err("One or more response validation checks failed".into()); }
    Ok(())
}

fn run_all_cases() -> Result<(), Box<dyn Error>> {
    let directory = data_dir();
    if !directory.is_dir() {
        return Err(format!("Data directory does not exist: {}", directory.display()).into());
    }

    let case_ids = discover_case_ids()?;
    if case_ids.is_empty() {
        println!("No case files found in {}", directory.display());
        return Ok(());
    }

    println!(
        "Running {} case(s) sequentially from {}.",
        case_ids.len(),
        directory.display()
    );
    println!("Underscore-prefixed files are excluded.\n");

    let total = case_ids.len();
    let mut succeeded = 0usize;
    let mut failed: Vec<(String, String)> = Vec::new();

    for (index, case_id) in case_ids.iter().enumerate() {
        println!(
            "\n==================== [{}/{}] {} ====================",
            index + 1,
            total,
            case_id
        );

        match run_case(case_id) {
            Ok(()) => {
                succeeded += 1;
                println!("\nCase {} completed successfully.", case_id);
            }
            Err(error) => {
                let message = error.to_string();
                eprintln!("\nCase {} failed: {}", case_id, message);
                failed.push((case_id.clone(), message));
            }
        }
    }

    println!("\n==================== Batch summary ====================");
    println!("Cases discovered: {}", total);
    println!("Succeeded: {}", succeeded);
    println!("Failed: {}", failed.len());

    if !failed.is_empty() {
        println!("\nFailed cases:");
        for (case_id, message) in &failed {
            println!("  {}: {}", case_id, message);
        }
        return Err(format!("{} of {} case(s) failed", failed.len(), total).into());
    }

    println!("All cases completed successfully.");
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--help" || flag == "-h" => {
            print_usage();
            Ok(())
        }
        [flag] if flag == "--list" => list_cases(),
        [flag] if flag == "--all" => run_all_cases(),
        [case_id] => run_case(case_id),
        [] => {
            print_usage();
            println!();
            list_cases()
        }
        _ => {
            print_usage();
            Err("Expected one case ID, --list, or --all".into())
        }
    }
}
