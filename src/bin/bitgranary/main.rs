use bitgranary::catalog::{Checkpoint, Verification};
use bitgranary::maintenance::{FileRole, PostingLayout, RewriteReport, SegmentLayout, SweepPlan};
use bitgranary::predicate::{Access, QueryMetrics, parse_literal};
use bitgranary::segments::DictionaryLayout;
use bitgranary::{Column, Engine, Error, Expr, Fault, Result, Schema, Value};
use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

mod args;

use args::{Command, ReadOptions, WriteOptions};

const HELP: &str = "Usage: bitgranary <database> <command> [arguments]

Commands:
  init <name:type>...       Types: int, text, enum=red,blue; use ? for nullable
  append <file|->           Headerless TSV, optional --index <column>
  query <expression>        Print selected IDs, counts and execution metrics
  classify <expression>     Print live row IDs in all three truth groups
  explain <expression>      Report the per-segment access path
  cursor <expression> <n>   Fetch a page; resume with --from <v1 token>
  row <id>                  Read one visible row
  verify                    Verify v1 structure and posting semantics
  layout                    Inspect live and indexed container layout
  posting <seg> <literal>   Inspect physical and visible bits in a value posting
  dictionary <seg> <col>    Inspect v1 local text codes and row counts
  schema                    Inspect declared columns and enum labels
  generations               Print retained generation numbers
  build-index <seg> <col>   Build or replace one segment's index
  delete <id,id,...>        Mark rows in one segment dead
  rewrite <seg>             Recompress the segment's index
  sweep [--keep <n>]        Reclaim files unreachable from retained generations
  sweep-plan [--keep <n>]   Inspect currently reclaimable files and sizes
  cache [--bytes <n>]       Inspect or resize the shared artifact cache; --clear empties it

Read options: --generation <n>, --mode auto|scan|index (query, explain, cursor)
Write fault controls: --interrupt <point> (return 75), --stop <point> (exit 86)
Cache: --cache-bytes <n> before the database path bounds shared artifact bytes
       (default BITGRANARY_CACHE_BYTES or 67108864); see the cache command";

fn main() -> ExitCode {
    let stderr = io::stderr();
    let argv = env::args_os().skip(1).collect::<Vec<_>>();
    if argv.len() == 1 && (argv[0] == "--help" || argv[0] == "-h") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let (root, command, cache_bytes) = match parse(argv) {
        Ok(arguments) => arguments,
        Err(err) => {
            eprintln!("{err}");
            eprintln!("Run bitgranary --help for usage.");
            return ExitCode::from(2);
        }
    };
    let stdout = io::stdout();
    let mut output = io::BufWriter::new(stdout.lock());
    let result = execute(&root, command, cache_bytes, &mut output).and_then(|()| {
        output.flush()?;
        Ok(())
    });
    if let Err(err) = result {
        let _ = writeln!(stderr.lock(), "{err}");
        return ExitCode::from(if matches!(err, Error::Interrupted(_)) {
            75
        } else {
            1
        });
    }
    ExitCode::SUCCESS
}

fn parse(mut arguments: Vec<OsString>) -> Result<(PathBuf, Command, Option<usize>)> {
    // An optional leading `--cache-bytes <n>` configures the shared cache for
    // this process before the database is opened.
    let mut cache_bytes = None;
    if arguments
        .first()
        .is_some_and(|word| word == "--cache-bytes")
    {
        if arguments.len() < 2 {
            return Err(args::invalid("missing cache byte capacity"));
        }
        let text = arguments.remove(1);
        let text = text
            .into_string()
            .map_err(|_| args::invalid("cache byte capacity must be ASCII"))?;
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(args::invalid("invalid cache byte capacity"));
        }
        cache_bytes = Some(
            text.parse()
                .map_err(|_| args::invalid("cache byte capacity overflows"))?,
        );
        arguments.remove(0);
    }
    if arguments.len() < 2 {
        return Err(args::invalid("database path and command are required"));
    }
    let remainder = arguments.split_off(1);
    let root = PathBuf::from(arguments.pop().expect("length checked"));
    let command = args::parse(remainder)?;
    Ok((root, command, cache_bytes))
}

fn execute(
    path: &Path,
    command: Command,
    cache_bytes: Option<usize>,
    output: &mut impl Write,
) -> Result<()> {
    let config = match cache_bytes {
        Some(bytes) => bitgranary::CacheConfig::new(bytes),
        None => bitgranary::CacheConfig::from_env(),
    };
    if let Command::Init(columns) = command {
        let engine = Engine::create_with_cache(path, Schema::new(columns)?, config)?;
        writeln!(
            output,
            "generation={} format=v1",
            engine.snapshot()?.generation()
        )?;
        return Ok(());
    }
    let engine = Engine::open_with_cache(path, config)?;
    match command {
        Command::Init(_) => unreachable!("init handled before opening"),
        Command::Append {
            path,
            index,
            options,
        } => {
            let hook = stop_at(options);
            let fault = options.fault(&hook);
            let report = if path == Path::new("-") {
                engine.ingest(io::stdin().lock(), index.as_deref(), fault)?
            } else {
                engine.ingest(BufReader::new(File::open(path)?), index.as_deref(), fault)?
            };
            writeln!(
                output,
                "generation={} segment={} first_row={} rows={} object_bytes={}",
                report.generation,
                report.segment,
                report.first_row,
                report.row_count,
                report.total_bytes_written
            )?;
        }
        Command::Query { expr, options } => {
            let view = view(&engine, options)?;
            let result = view.query(&Expr::parse(&expr)?, options.mode)?;
            writeln!(
                output,
                "generation={} matched={} rejected={} unknown={}",
                result.generation,
                result.counts.matched,
                result.counts.rejected,
                result.counts.unknown
            )?;
            write_ids(output, &result.ids)?;
            write_metrics(output, result.metrics)?;
        }
        Command::Classify { expr, options } => {
            let result = view(&engine, options)?.classify(&Expr::parse(&expr)?, options.mode)?;
            writeln!(output, "generation={}", result.generation)?;
            for (label, rows) in [
                ("true", result.matched.as_slice()),
                ("false", result.rejected.as_slice()),
                ("unknown", result.unknown.as_slice()),
            ] {
                write!(output, "{label}=")?;
                write_list(output, rows)?;
                writeln!(output)?;
            }
            write_metrics(output, result.metrics)?;
        }
        Command::Explain { expr, options } => {
            let view = view(&engine, options)?;
            let plans = view.explain(&Expr::parse(&expr)?, options.mode)?;
            writeln!(
                output,
                "generation={} segments={}",
                view.generation(),
                plans.len()
            )?;
            for plan in plans {
                write!(
                    output,
                    "segment={} first_row={} rows={}",
                    plan.segment, plan.first_row, plan.row_count
                )?;
                for (name, access) in plan.columns {
                    let path = match access {
                        Access::Bitmap => "bitmap",
                        Access::Scan => "scan",
                    };
                    write!(output, " {name}={path}")?;
                }
                writeln!(output)?;
            }
        }
        Command::Cursor {
            expr,
            limit,
            resume,
            options,
        } => {
            let expr = Expr::parse(&expr)?;
            let mut cursor = match resume {
                Some(token) => engine.resume(token, expr, options.mode)?,
                None => view(&engine, options)?.cursor(expr, options.mode)?,
            };
            let page = cursor.next_page(limit)?;
            writeln!(output, "generation={}", page.generation)?;
            write_ids(output, &page.ids)?;
            match page.next {
                Some(token) => writeln!(output, "next={token}")?,
                None => writeln!(output, "next=-")?,
            }
            write_metrics(output, page.metrics)?;
        }
        Command::Row(id, generation) => {
            let snapshot = view(
                &engine,
                ReadOptions {
                    generation,
                    ..ReadOptions::default()
                },
            )?;
            if let Some(fields) = snapshot.row(id)? {
                write!(output, "row={id}")?;
                for item in fields {
                    write!(output, "\t")?;
                    write_value(output, &item)?;
                }
                writeln!(output)?;
            } else {
                writeln!(output, "row={id} absent")?;
            }
        }
        Command::Verify(generation) => {
            let snapshot = view(
                &engine,
                ReadOptions {
                    generation,
                    ..ReadOptions::default()
                },
            )?;
            write_verification(output, snapshot.verify()?)?;
        }
        Command::Layout(generation) => {
            let snapshot = view(
                &engine,
                ReadOptions {
                    generation,
                    ..ReadOptions::default()
                },
            )?;
            writeln!(output, "generation={}", snapshot.generation())?;
            for segment in snapshot.layout()? {
                write_layout(output, segment)?;
            }
        }
        Command::Posting {
            segment,
            literal,
            generation,
        } => {
            let snapshot = view(
                &engine,
                ReadOptions {
                    generation,
                    ..ReadOptions::default()
                },
            )?;
            let layout = snapshot.posting_layout(segment, &parse_literal(&literal)?)?;
            write_posting(output, layout)?;
        }
        Command::Dictionary {
            segment,
            column,
            generation,
        } => {
            let snapshot = view(
                &engine,
                ReadOptions {
                    generation,
                    ..ReadOptions::default()
                },
            )?;
            write_dictionary(output, snapshot.dictionary(segment, &column)?)?;
        }
        Command::Schema => {
            for column in engine.snapshot()?.schema().columns() {
                write_column(output, column)?;
            }
        }
        Command::Generations => {
            let generations = engine.retained_generations()?;
            write!(output, "generations=")?;
            write_list(output, &generations)?;
            writeln!(output)?;
        }
        Command::BuildIndex {
            segment,
            column,
            options,
        } => {
            let hook = stop_at(options);
            write_rewrite(
                output,
                engine.build_index(segment, &column, options.fault(&hook))?,
            )?;
        }
        Command::Delete { rows, options } => {
            let hook = stop_at(options);
            let report = engine.delete(&rows, options.fault(&hook))?;
            writeln!(
                output,
                "generation={} removed={} live_bytes={}",
                report.generation, report.removed, report.live_bytes_written
            )?;
        }
        Command::Rewrite { segment, options } => {
            let hook = stop_at(options);
            write_rewrite(output, engine.rewrite(segment, options.fault(&hook))?)?;
        }
        Command::Sweep { keep, options } => {
            let hook = stop_at(options);
            let report = engine.sweep(keep, options.fault(&hook))?;
            writeln!(
                output,
                "generation={} manifests_removed={} objects_removed={}",
                report.generation, report.manifests_removed, report.artifacts_removed
            )?;
            write!(output, "retained=")?;
            write_list(output, &report.retained)?;
            writeln!(output)?;
        }
        Command::SweepPlan { keep } => {
            write_sweep_plan(output, engine.preview_sweep(keep)?)?;
        }
        Command::Cache { bytes, clear } => {
            if let Some(bytes) = bytes {
                engine.set_cache_capacity(bytes);
            }
            if clear {
                engine.clear_cache();
            }
            write_cache_stats(output, engine.cache_stats())?;
        }
    }
    Ok(())
}

fn stop_at(options: WriteOptions) -> impl Fn(Checkpoint) -> Result<()> {
    move |point| {
        if options.stop == Some(point) {
            eprintln!("controlled process exit at {point}");
            std::process::exit(86);
        }
        Ok(())
    }
}

fn view(engine: &Engine, options: ReadOptions) -> Result<bitgranary::Snapshot> {
    match options.generation {
        Some(generation) => engine.snapshot_at(generation),
        None => engine.snapshot(),
    }
}

fn write_list(output: &mut impl Write, numbers: &[u64]) -> io::Result<()> {
    if let Some((first, rest)) = numbers.split_first() {
        write!(output, "{first}")?;
        for number in rest {
            write!(output, ",{number}")?;
        }
    }
    Ok(())
}

fn write_ids(output: &mut impl Write, ids: &[u64]) -> io::Result<()> {
    write!(output, "ids=")?;
    write_list(output, ids)?;
    writeln!(output)
}

fn write_metrics(output: &mut impl Write, metrics: QueryMetrics) -> io::Result<()> {
    writeln!(
        output,
        "segments={} data_bytes={} live_bytes={} index_bytes={} index_reads={} index_blocks={} dictionary_entries={} row_evaluations={} ids_enumerated={} cache_hits={}",
        metrics.segments_read,
        metrics.data_bytes,
        metrics.live_bytes,
        metrics.index_bytes,
        metrics.index_reads,
        metrics.index_blocks_decoded,
        metrics.dictionary_entries_examined,
        metrics.row_evaluations,
        metrics.result_ids_enumerated,
        metrics.segment_cache_hits + metrics.live_cache_hits + metrics.index_cache_hits
    )
}

fn write_value(output: &mut impl Write, value: &Value) -> io::Result<()> {
    match value {
        Value::Null => write!(output, "NULL"),
        Value::Integer(value) => write!(output, "{value}"),
        Value::Text(value) => write!(output, "{value:?}"),
    }
}

fn write_column(output: &mut impl Write, column: &Column) -> io::Result<()> {
    write!(
        output,
        "column={} kind={} nullable={}",
        column.name(),
        column.kind(),
        column.nullable()
    )?;
    if let Some(values) = column.enum_values() {
        write!(output, " labels={values:?}")?;
    }
    writeln!(output)
}

fn write_verification(output: &mut impl Write, report: Verification) -> io::Result<()> {
    writeln!(
        output,
        "generation={} segments={} rows={} live={} indexes={} data_bytes={} live_bytes={} index_bytes={} index_blocks={}",
        report.generation,
        report.segments,
        report.physical_rows,
        report.live_rows,
        report.indexes,
        report.segment_bytes,
        report.live_bytes,
        report.index_bytes,
        report.index_blocks
    )
}

fn write_layout(output: &mut impl Write, segment: SegmentLayout) -> io::Result<()> {
    write!(
        output,
        "segment={} first_row={} data_generation={} live_generation={} rows={} live={} live_sparse={} live_dense={}",
        segment.segment,
        segment.first_row,
        segment.data_generation,
        segment.live_generation,
        segment.physical_rows,
        segment.live.cardinality,
        segment.live.sparse_blocks,
        segment.live.dense_blocks
    )?;
    if let (Some(generation), Some(column), Some(index)) = (
        segment.index_generation,
        segment.index_column,
        segment.index,
    ) {
        write!(
            output,
            " index_generation={generation} index_column={column} index_bits={} index_sparse={} index_dense={} index_bytes={}",
            index.cardinality, index.sparse_blocks, index.dense_blocks, segment.index_bytes
        )?;
    }
    writeln!(output)
}

fn write_posting(output: &mut impl Write, layout: PostingLayout) -> io::Result<()> {
    writeln!(
        output,
        "segment={} column={} index_generation={} physical_bits={} visible_bits={}",
        layout.segment,
        layout.column,
        layout.index_generation,
        layout.physical_bits,
        layout.visible_bits
    )?;
    for block in layout.blocks {
        let encoding = match block.encoding {
            bitgranary::bitmap::Encoding::Sparse => "sparse",
            bitgranary::bitmap::Encoding::Dense => "dense",
        };
        writeln!(
            output,
            "block={} first_row={} width={} bits={} encoding={encoding} encoded_bytes={}",
            block.block,
            layout.first_row + u64::from(block.first_position),
            block.valid_positions,
            block.cardinality,
            block.encoded_bytes
        )?;
    }
    Ok(())
}

fn write_dictionary(output: &mut impl Write, dictionary: DictionaryLayout) -> io::Result<()> {
    writeln!(
        output,
        "segment={} column={} data_generation={} values={} physical_nulls={} visible_nulls={}",
        dictionary.segment,
        dictionary.column,
        dictionary.data_generation,
        dictionary.entries.len(),
        dictionary.physical_nulls,
        dictionary.visible_nulls
    )?;
    for entry in dictionary.entries {
        writeln!(
            output,
            "code={} value={:?} physical={} visible={}",
            entry.code, entry.value, entry.physical_rows, entry.visible_rows
        )?;
    }
    Ok(())
}

fn write_sweep_plan(output: &mut impl Write, plan: SweepPlan) -> io::Result<()> {
    writeln!(
        output,
        "generation={} reclaimable_files={} reclaimable_bytes={}",
        plan.generation,
        plan.files.len(),
        plan.reclaimable_bytes()
    )?;
    write!(output, "retained=")?;
    write_list(output, &plan.retained)?;
    writeln!(output)?;
    for file in plan.files {
        let directory = match file.role {
            FileRole::Manifest => "generations",
            FileRole::Object => "objects",
        };
        writeln!(
            output,
            "file={directory}/{} generation={} bytes={}",
            file.name.display(),
            file.generation,
            file.bytes
        )?;
    }
    Ok(())
}

fn write_cache_stats(output: &mut impl Write, stats: bitgranary::CacheStats) -> io::Result<()> {
    writeln!(
        output,
        "cache_capacity_bytes={} cache_used_bytes={} cache_entries={} cache_hits={} cache_misses={} cache_evictions={}",
        stats.capacity_bytes,
        stats.used_bytes,
        stats.entries,
        stats.hits,
        stats.misses,
        stats.evictions
    )
}

fn write_rewrite(output: &mut impl Write, report: RewriteReport) -> io::Result<()> {
    writeln!(
        output,
        "generation={} segment={} prior_index_bytes={} index_bytes={} index_bits={} sparse={} dense={}",
        report.generation,
        report.segment,
        report.previous_bytes,
        report.artifact_bytes,
        report.layout.cardinality,
        report.layout.sparse_blocks,
        report.layout.dense_blocks
    )
}
