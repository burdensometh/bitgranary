use super::{Checkpoint, Column, Fault};
use bitgranary::{Error, Generation, Kind, Mode, Result, ResumeToken, RowId};
use std::ffi::OsString;
use std::path::PathBuf;
use std::str::FromStr;

pub(super) enum Command {
    Init(Vec<Column>),
    Append {
        path: PathBuf,
        index: Option<String>,
        options: WriteOptions,
    },
    Query {
        expr: String,
        options: ReadOptions,
    },
    Classify {
        expr: String,
        options: ReadOptions,
    },
    Explain {
        expr: String,
        options: ReadOptions,
    },
    Cursor {
        expr: String,
        limit: usize,
        resume: Option<ResumeToken>,
        options: ReadOptions,
    },
    Row(RowId, Option<Generation>),
    Fetch {
        rows: Vec<RowId>,
        fields: Option<Vec<String>>,
        generation: Option<Generation>,
    },
    Verify(Option<Generation>),
    Layout(Option<Generation>),
    Posting {
        segment: u64,
        literal: String,
        generation: Option<Generation>,
    },
    Dictionary {
        segment: u64,
        column: String,
        generation: Option<Generation>,
    },
    Schema,
    Generations,
    BuildIndex {
        segment: u64,
        column: String,
        options: WriteOptions,
    },
    Delete {
        rows: Vec<RowId>,
        options: WriteOptions,
    },
    Rewrite {
        segment: u64,
        options: WriteOptions,
    },
    Sweep {
        keep: usize,
        options: WriteOptions,
    },
    SweepPlan {
        keep: usize,
    },
}

#[derive(Clone, Copy, Default)]
pub(super) struct ReadOptions {
    pub generation: Option<Generation>,
    pub mode: Mode,
}

#[derive(Clone, Copy, Default)]
pub(super) struct WriteOptions {
    pub stop: Option<Checkpoint>,
    interrupt: Option<Checkpoint>,
}

impl WriteOptions {
    pub fn fault(self, hook: &dyn Fn(Checkpoint) -> Result<()>) -> Fault<'_> {
        if let Some(point) = self.interrupt {
            Fault::Interrupt(point)
        } else if self.stop.is_some() {
            Fault::Hook(hook)
        } else {
            Fault::None
        }
    }
}

pub(super) fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

pub(super) fn parse(arguments: Vec<OsString>) -> Result<Command> {
    let mut input = Args {
        remaining: arguments.into_iter(),
    };
    let name = input.text("command")?;
    let command = match name.as_str() {
        "init" => Command::Init(
            input
                .remaining
                .map(|word| {
                    let word = word
                        .into_string()
                        .map_err(|_| invalid("column definition must be UTF-8"))?;
                    parse_column(&word)
                })
                .collect::<Result<_>>()?,
        ),
        "append" => {
            let path = PathBuf::from(input.word("TSV file")?);
            let options = input.write_options(true, false, Change::Append)?;
            Command::Append {
                path,
                index: options.column,
                options: options.fault,
            }
        }
        "query" | "explain" | "classify" => {
            let expr = input.text("expression")?;
            let (options, _) = input.read_options(true, false)?;
            match name.as_str() {
                "query" => Command::Query { expr, options },
                "classify" => Command::Classify { expr, options },
                _ => Command::Explain { expr, options },
            }
        }
        "cursor" => {
            let expr = input.text("expression")?;
            let limit = input.value("page size")?;
            let (options, resume) = input.read_options(true, true)?;
            Command::Cursor {
                expr,
                limit,
                resume,
                options,
            }
        }
        "row" => {
            let id = input.value("row ID")?;
            let (options, _) = input.read_options(false, false)?;
            Command::Row(id, options.generation)
        }
        "fetch" | "fetch-rows" => {
            let text = input.text("comma-separated row IDs")?;
            let rows = parse_row_list(&text)?;
            let mut fields = None;
            let mut generation = None;
            while let Some(option) = input.option()? {
                match option.as_str() {
                    "--fields" if fields.is_none() => {
                        fields = Some(parse_field_list(&input.text("field list")?)?)
                    }
                    "--generation" if generation.is_none() => {
                        generation = Some(input.value("generation")?)
                    }
                    _ => {
                        return Err(invalid(format!("unexpected or repeated option {option:?}")));
                    }
                }
            }
            Command::Fetch {
                rows,
                fields,
                generation,
            }
        }
        "verify" | "layout" => {
            let (options, _) = input.read_options(false, false)?;
            if name == "verify" {
                Command::Verify(options.generation)
            } else {
                Command::Layout(options.generation)
            }
        }
        "posting" => {
            let segment = input.value("segment ID")?;
            let literal = input.text("SQL literal")?;
            let (options, _) = input.read_options(false, false)?;
            Command::Posting {
                segment,
                literal,
                generation: options.generation,
            }
        }
        "dictionary" => {
            let segment = input.value("segment ID")?;
            let column = input.text("text column")?;
            let (options, _) = input.read_options(false, false)?;
            Command::Dictionary {
                segment,
                column,
                generation: options.generation,
            }
        }
        "schema" | "generations" => {
            input.finish()?;
            if name == "schema" {
                Command::Schema
            } else {
                Command::Generations
            }
        }
        "build-index" => {
            let segment = input.value("segment ID")?;
            let column = input.text("index column")?;
            let options = input.write_options(false, false, Change::Index)?.fault;
            Command::BuildIndex {
                segment,
                column,
                options,
            }
        }
        "delete" => {
            let text = input.text("comma-separated row IDs")?;
            let rows = text
                .split(',')
                .map(|part| number(part, "row ID"))
                .collect::<Result<_>>()?;
            let options = input.write_options(false, false, Change::Delete)?.fault;
            Command::Delete { rows, options }
        }
        "rewrite" => {
            let segment = input.value("segment ID")?;
            let options = input.write_options(false, false, Change::Index)?.fault;
            Command::Rewrite { segment, options }
        }
        "sweep" => {
            let Tail { fault, keep, .. } = input.write_options(false, true, Change::Sweep)?;
            Command::Sweep {
                keep: keep.unwrap_or(1),
                options: fault,
            }
        }
        "sweep-plan" => {
            let options = input.write_options(false, true, Change::Preview)?;
            Command::SweepPlan {
                keep: options.keep.unwrap_or(1),
            }
        }
        _ => return Err(invalid(format!("unknown command {name:?}"))),
    };
    Ok(command)
}

fn parse_column(definition: &str) -> Result<Column> {
    let (name, type_spec) = definition
        .split_once(':')
        .ok_or_else(|| invalid("expected column definition name:type"))?;
    let (kind, labels) = type_spec
        .split_once('=')
        .map_or((type_spec, None), |(kind, values)| (kind, Some(values)));
    let nullable = kind.ends_with('?');
    let kind = kind.strip_suffix('?').unwrap_or(kind);
    match (kind, labels) {
        ("int", None) => Column::new(name, Kind::Integer, nullable),
        ("text", None) => Column::new(name, Kind::Text, nullable),
        ("enum", Some(labels)) if !labels.is_empty() && !labels.split(',').any(str::is_empty) => {
            Column::enumeration(name, nullable, labels.split(',').map(str::to_owned))
        }
        _ => Err(invalid(format!(
            "unknown or incomplete column type {type_spec:?}"
        ))),
    }
}

fn number<T: FromStr>(text: &str, label: &str) -> Result<T> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid(format!("invalid {label}")));
    }
    text.parse()
        .map_err(|_| invalid(format!("{label} outside supported range")))
}

fn parse_row_list(text: &str) -> Result<Vec<RowId>> {
    text.split(',').map(|part| number(part, "row ID")).collect()
}

fn parse_field_list(text: &str) -> Result<Vec<String>> {
    let fields: Vec<String> = text.split(',').map(str::to_owned).collect();
    if fields.iter().any(|field| field.is_empty()) {
        return Err(invalid("field list must contain non-empty column names"));
    }
    Ok(fields)
}

fn parse_mode(value: &str) -> Result<Mode> {
    match value {
        "auto" => Ok(Mode::Auto),
        "scan" => Ok(Mode::Scan),
        "index" => Ok(Mode::RequireIndex),
        _ => Err(invalid("read mode must be auto, scan or index")),
    }
}

#[derive(Clone, Copy)]
enum Change {
    Append,
    Index,
    Delete,
    Sweep,
    Preview,
}

impl Change {
    fn accepts(self, point: Checkpoint, has_column: bool) -> bool {
        if matches!(self, Self::Preview) {
            return false;
        }
        match point {
            Checkpoint::BeforeIndex => {
                matches!(self, Self::Index) || matches!(self, Self::Append) && has_column
            }
            Checkpoint::BeforeSweep | Checkpoint::DuringSweep => matches!(self, Self::Sweep),
            Checkpoint::AfterArtifacts | Checkpoint::BeforePublish | Checkpoint::AfterPublish => {
                !matches!(self, Self::Sweep)
            }
        }
    }
}

#[derive(Default)]
struct Tail {
    column: Option<String>,
    keep: Option<usize>,
    fault: WriteOptions,
}

struct Args {
    remaining: std::vec::IntoIter<OsString>,
}

impl Args {
    fn word(&mut self, label: &str) -> Result<OsString> {
        self.remaining
            .next()
            .ok_or_else(|| invalid(format!("missing {label}")))
    }

    fn text(&mut self, label: &str) -> Result<String> {
        self.word(label)?
            .into_string()
            .map_err(|_| invalid(format!("{label} must be UTF-8")))
    }

    fn value<T: FromStr>(&mut self, label: &str) -> Result<T> {
        number(&self.text(label)?, label)
    }

    fn option(&mut self) -> Result<Option<String>> {
        self.remaining
            .next()
            .map(|word| {
                word.into_string()
                    .map_err(|_| invalid("option must be UTF-8"))
            })
            .transpose()
    }

    fn finish(mut self) -> Result<()> {
        if self.remaining.next().is_some() {
            Err(invalid("unexpected trailing argument"))
        } else {
            Ok(())
        }
    }

    fn read_options(
        mut self,
        allow_mode: bool,
        allow_resume: bool,
    ) -> Result<(ReadOptions, Option<ResumeToken>)> {
        let mut generation = None;
        let mut mode = None;
        let mut resume = None;
        while let Some(option) = self.option()? {
            match option.as_str() {
                "--generation" if generation.is_none() => {
                    generation = Some(self.value("generation")?)
                }
                "--mode" if allow_mode && mode.is_none() => {
                    mode = Some(parse_mode(&self.text("read mode")?)?)
                }
                "--from" if allow_resume && resume.is_none() => {
                    resume = Some(self.text("resume token")?.parse()?)
                }
                _ => return Err(invalid(format!("unexpected or repeated option {option:?}"))),
            }
        }
        if resume.is_some() && generation.is_some() {
            return Err(invalid("resume token already supplies the generation"));
        }
        Ok((
            ReadOptions {
                generation,
                mode: mode.unwrap_or_default(),
            },
            resume,
        ))
    }

    fn write_options(
        mut self,
        allow_column: bool,
        allow_keep: bool,
        change: Change,
    ) -> Result<Tail> {
        let mut tail = Tail::default();
        while let Some(option) = self.option()? {
            match option.as_str() {
                "--index" if allow_column && tail.column.is_none() => {
                    tail.column = Some(self.text("indexed column")?)
                }
                "--keep" if allow_keep && tail.keep.is_none() => {
                    tail.keep = Some(self.value("generation retention count")?)
                }
                "--stop" | "--interrupt"
                    if tail.fault.stop.is_none() && tail.fault.interrupt.is_none() =>
                {
                    let point = self.text("checkpoint")?.parse()?;
                    if option == "--stop" {
                        tail.fault.stop = Some(point);
                    } else {
                        tail.fault.interrupt = Some(point);
                    }
                }
                _ => return Err(invalid(format!("unexpected or repeated option {option:?}"))),
            }
        }
        if let Some(point) = tail.fault.stop.or(tail.fault.interrupt) {
            if !change.accepts(point, tail.column.is_some()) {
                return Err(invalid(format!(
                    "checkpoint {point} does not belong to this operation"
                )));
            }
        }
        Ok(tail)
    }
}
