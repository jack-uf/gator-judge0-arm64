use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    InQueue = 1,
    Processing = 2,
    Accepted = 3,
    WrongAnswer = 4,
    TimeLimitExceeded = 5,
    CompilationError = 6,
    Sigsegv = 7,
    Sigxfsz = 8,
    Sigfpe = 9,
    Sigabrt = 10,
    Nzec = 11,
    RuntimeErrorOther = 12,
    InternalError = 13,
    ExecFormatError = 14,
}

impl Status {
    pub fn id(self) -> u8 {
        self as u8
    }

    pub fn description(self) -> &'static str {
        match self {
            Status::InQueue => "In Queue",
            Status::Processing => "Processing",
            Status::Accepted => "Accepted",
            Status::WrongAnswer => "Wrong Answer",
            Status::TimeLimitExceeded => "Time Limit Exceeded",
            Status::CompilationError => "Compilation Error",
            Status::Sigsegv => "Runtime Error (SIGSEGV)",
            Status::Sigxfsz => "Runtime Error (SIGXFSZ)",
            Status::Sigfpe => "Runtime Error (SIGFPE)",
            Status::Sigabrt => "Runtime Error (SIGABRT)",
            Status::Nzec => "Runtime Error (NZEC)",
            Status::RuntimeErrorOther => "Runtime Error (Other)",
            Status::InternalError => "Internal Error",
            Status::ExecFormatError => "Exec Format Error",
        }
    }

    pub fn from_signal(sig: Option<i32>) -> Self {
        match sig.unwrap_or(0) {
            11 => Status::Sigsegv,
            25 => Status::Sigxfsz,
            8 => Status::Sigfpe,
            6 => Status::Sigabrt,
            _ => Status::RuntimeErrorOther,
        }
    }

    pub fn all() -> &'static [Status] {
        &[
            Status::InQueue,
            Status::Processing,
            Status::Accepted,
            Status::WrongAnswer,
            Status::TimeLimitExceeded,
            Status::CompilationError,
            Status::Sigsegv,
            Status::Sigxfsz,
            Status::Sigfpe,
            Status::Sigabrt,
            Status::Nzec,
            Status::RuntimeErrorOther,
            Status::InternalError,
            Status::ExecFormatError,
        ]
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Language {
    pub id: u32,
    pub name: &'static str,
    pub is_archived: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compile_cmd: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_cmd: Option<&'static str>,
}

impl Language {
    pub fn is_project(&self) -> bool {
        self.id == 89
    }

    pub fn is_cpp(&self) -> bool {
        self.id == 54
    }

    pub fn is_c(&self) -> bool {
        self.id == 50
    }
}

pub fn supported_languages() -> &'static [Language] {
    static LANGS: &[Language] = &[
        Language {
            id: 46,
            name: "Bash (5.1)",
            is_archived: false,
            source_file: Some("script.sh"),
            compile_cmd: None,
            run_cmd: Some("/bin/bash script.sh"),
        },
        Language {
            id: 50,
            name: "C (GCC 13)",
            is_archived: false,
            source_file: Some("main.c"),
            compile_cmd: Some("/usr/bin/gcc %s main.c"),
            run_cmd: Some("./a.out"),
        },
        Language {
            id: 54,
            name: "C++ (GCC 13)",
            is_archived: false,
            source_file: Some("main.cpp"),
            compile_cmd: Some("/usr/bin/g++ %s main.cpp"),
            run_cmd: Some("./a.out"),
        },
        Language {
            id: 85,
            name: "Perl (5.38)",
            is_archived: false,
            source_file: Some("script.pl"),
            compile_cmd: None,
            run_cmd: Some("/usr/bin/perl script.pl"),
        },
        Language {
            id: 89,
            name: "Multi-file program",
            is_archived: false,
            source_file: None,
            compile_cmd: None,
            run_cmd: None,
        },
    ];
    LANGS
}

pub fn find_language(id: u32) -> Option<&'static Language> {
    supported_languages().iter().find(|l| l.id == id)
}

#[derive(Debug, Clone, Deserialize)]
pub struct TestCaseInput {
    pub stdin: Option<String>,
    pub expected_output: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DecodedTestCase {
    pub stdin: Vec<u8>,
    pub expected_output: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateSubmissionRequest {
    pub source_code: Option<String>,
    pub language_id: Option<u32>,
    pub compiler_options: Option<String>,
    pub command_line_arguments: Option<String>,
    pub number_of_runs: Option<u32>,
    pub stdin: Option<String>,
    pub expected_output: Option<String>,
    pub cpu_time_limit: Option<f64>,
    pub cpu_extra_time: Option<f64>,
    pub wall_time_limit: Option<f64>,
    pub memory_limit: Option<u64>,
    pub stack_limit: Option<u64>,
    pub max_processes_and_or_threads: Option<u32>,
    pub enable_per_process_and_thread_time_limit: Option<bool>,
    pub enable_per_process_and_thread_memory_limit: Option<bool>,
    pub max_file_size: Option<u64>,
    pub redirect_stderr_to_stdout: Option<bool>,
    pub enable_network: Option<bool>,
    pub additional_files: Option<String>,
    pub tests: Option<Vec<TestCaseInput>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BatchCreateRequest {
    pub submissions: Vec<CreateSubmissionRequest>,
}

#[derive(Debug, Clone)]
pub struct SubmissionJob {
    pub token: String,
    pub language: &'static Language,
    pub source_code: Vec<u8>,
    pub stdin: Vec<u8>,
    pub expected_output: Option<Vec<u8>>,
    pub additional_files: Option<Vec<u8>>,
    pub compiler_options: Option<String>,
    pub command_line_arguments: Option<String>,
    pub number_of_runs: u32,
    pub cpu_time_limit: f64,
    pub cpu_extra_time: f64,
    pub wall_time_limit: f64,
    pub memory_limit: u64,
    pub stack_limit: u64,
    pub max_processes_and_or_threads: u32,
    pub _enable_per_process_and_thread_time_limit: bool,
    pub _enable_per_process_and_thread_memory_limit: bool,
    pub max_file_size: u64,
    pub redirect_stderr_to_stdout: bool,
    pub enable_network: bool,
    pub tests: Option<Vec<DecodedTestCase>>,
}

#[derive(Debug, Clone)]
pub struct SubmissionRecord {
    pub token: String,
    pub language_id: u32,
    pub language_name: &'static str,
    pub status: Status,
    pub stdout: Option<Vec<u8>>,
    pub stderr: Option<Vec<u8>>,
    pub compile_output: Option<Vec<u8>>,
    pub message: Option<Vec<u8>>,
    pub time: Option<String>,
    pub wall_time: Option<String>,
    pub memory: Option<u64>,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub _created_at_ms: u64,
    pub _finished_at_ms: Option<u64>,
}

impl SubmissionRecord {
    pub fn pending(token: String, language: &'static Language, now_ms: u64) -> Self {
        Self {
            token,
            language_id: language.id,
            language_name: language.name,
            status: Status::InQueue,
            stdout: None,
            stderr: None,
            compile_output: None,
            message: None,
            time: None,
            wall_time: None,
            memory: None,
            exit_code: None,
            exit_signal: None,
            _created_at_ms: now_ms,
            _finished_at_ms: None,
        }
    }

    pub fn to_json(
        &self,
        base64_encoded: bool,
        fields: Option<&HashSet<String>>,
    ) -> Result<Value, &'static str> {
        let include = |name: &str| match fields {
            None => matches!(
                name,
                "token"
                    | "time"
                    | "memory"
                    | "stdout"
                    | "stderr"
                    | "compile_output"
                    | "message"
                    | "status"
            ),
            Some(set) => set.contains("*") || set.contains(name),
        };

        let encode_bytes = |opt: &Option<Vec<u8>>| -> Result<Value, &'static str> {
            match opt {
                None => Ok(Value::Null),
                Some(bytes) if bytes.is_empty() => Ok(Value::Null),
                Some(bytes) => {
                    if base64_encoded {
                        Ok(Value::String(
                            base64::engine::general_purpose::STANDARD.encode(bytes),
                        ))
                    } else {
                        match std::str::from_utf8(bytes) {
                            Ok(s) => Ok(Value::String(s.to_string())),
                            Err(_) => Err("utf8_conversion_error"),
                        }
                    }
                }
            }
        };

        let mut map = Map::new();
        if include("token") {
            map.insert("token".into(), Value::String(self.token.clone()));
        }
        if include("status") {
            let mut st = Map::new();
            st.insert("id".into(), Value::Number(self.status.id().into()));
            st.insert(
                "description".into(),
                Value::String(self.status.description().to_string()),
            );
            map.insert("status".into(), Value::Object(st));
        }
        if include("status_id") {
            map.insert("status_id".into(), Value::Number(self.status.id().into()));
        }
        if include("language_id") {
            map.insert("language_id".into(), Value::Number(self.language_id.into()));
        }
        if include("language") {
            let mut l = Map::new();
            l.insert("id".into(), Value::Number(self.language_id.into()));
            l.insert("name".into(), Value::String(self.language_name.to_string()));
            map.insert("language".into(), Value::Object(l));
        }
        if include("stdout") {
            map.insert("stdout".into(), encode_bytes(&self.stdout)?);
        }
        if include("stderr") {
            map.insert("stderr".into(), encode_bytes(&self.stderr)?);
        }
        if include("compile_output") {
            map.insert("compile_output".into(), encode_bytes(&self.compile_output)?);
        }
        if include("message") {
            map.insert("message".into(), encode_bytes(&self.message)?);
        }
        if include("time") {
            map.insert(
                "time".into(),
                self.time
                    .as_ref()
                    .map(|t| Value::String(t.clone()))
                    .unwrap_or(Value::Null),
            );
        }
        if include("wall_time") {
            map.insert(
                "wall_time".into(),
                self.wall_time
                    .as_ref()
                    .map(|t| Value::String(t.clone()))
                    .unwrap_or(Value::Null),
            );
        }
        if include("memory") {
            map.insert(
                "memory".into(),
                self.memory
                    .map(|m| Value::Number(m.into()))
                    .unwrap_or(Value::Null),
            );
        }
        if include("exit_code") {
            map.insert(
                "exit_code".into(),
                self.exit_code
                    .map(|c| Value::Number(c.into()))
                    .unwrap_or(Value::Null),
            );
        }
        if include("exit_signal") {
            map.insert(
                "exit_signal".into(),
                self.exit_signal
                    .map(|s| Value::Number(s.into()))
                    .unwrap_or(Value::Null),
            );
        }

        Ok(Value::Object(map))
    }
}

pub fn decode_base64_field(value: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = value.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|e| format!("invalid base64: {e}"))
}
