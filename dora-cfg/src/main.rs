use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};

use config::wire;
use serde::de::DeserializeOwned;

#[derive(Parser, Debug, Clone, PartialEq, Eq)]
#[clap(author, version, about, long_about = None)]
/// Cli tool for parsing config & JSON schema
pub struct Args {
    /// path to dora config. We will determine format from extension. If no extension, we will attempt JSON & YAML
    #[clap(short = 'p', long, value_parser)]
    pub path: PathBuf,
    /// print the parsed wire format or the dora internal config format
    #[clap(short = 'f', long, value_parser)]
    pub format: Option<Format>,
    /// path to JSON schema. Config must be in JSON format and use `.json` extension
    #[clap(short = 's', long, value_parser)]
    pub schema: Option<PathBuf>,
}

#[derive(Parser, Debug, Clone, PartialEq, Eq, ValueEnum)]
pub enum Format {
    Wire,
    Internal,
}

fn main() -> Result<()> {
    let args = Args::parse();
    println!("found config at path = {}", args.path.display());

    parse_schema(&args)?;
    if let Some(format) = &args.format {
        match format {
            Format::Wire => {
                let wire_cfg = parse_wire::<wire::Config>(&args)?;
                println!("printing wire format");
                println!("{wire_cfg:#?}");
            }
            Format::Internal => {
                let cfg = config::v4::Config::try_from(parse_wire::<wire::Config>(&args)?)?;
                println!("parsed wire format into dora internal format, pretty printing");
                println!("{cfg:#?}");
            }
        }
    }

    Ok(())
}

fn parse_schema(args: &Args) -> Result<()> {
    if let Some(schema) = &args.schema {
        let parsed = serde_json::from_str::<serde_json::Value>(
            &std::fs::read_to_string(schema).context("failed to find schema")?,
        )?;
        let input = parse_wire::<serde_json::Value>(args)?;
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .build(&parsed)
            .expect("failed to compile schema"); // can't use ? static lifetime on error
        // `validate` only yields the first error; `iter_errors` reports them all
        let errors: Vec<_> = validator.iter_errors(&input).collect();
        return if errors.is_empty() {
            println!("json schema validated");
            Ok(())
        } else {
            for err in &errors {
                eprintln!("{err}");
            }
            Err(anyhow::anyhow!("failed to validate schema"))
        };
    }
    Ok(())
}

fn parse_wire<T: DeserializeOwned>(args: &Args) -> Result<T> {
    let input = std::fs::read_to_string(&args.path).context("failed to find config")?;

    Ok(match args.path.extension() {
        Some(ext) if ext == "json" => serde_json::from_str(&input)?,
        Some(ext) if ext == "yaml" => config::yaml::from_str(&input)?,
        _ => match serde_json::from_str(&input) {
            Ok(r) => r,
            Err(_err) => {
                println!("failed parsing from json, trying yaml");
                config::yaml::from_str(&input)?
            }
        },
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    /// Mirrors the validation path used by [`parse_schema`], covering the
    /// jsonschema 0.46 API (`options().with_draft(..).build()` + `iter_errors`)
    /// adopted in the 0.16 -> 0.46 upgrade (`compile`/`validate` were removed).
    fn validate(
        schema: &serde_json::Value,
        instance: &serde_json::Value,
    ) -> Result<(), Vec<String>> {
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .build(schema)
            .expect("failed to compile schema");
        let errors: Vec<String> = validator
            .iter_errors(instance)
            .map(|e| e.to_string())
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    fn sample_schema() -> serde_json::Value {
        json!({
            "type": "object",
            "properties": { "port": { "type": "integer" } },
            "required": ["port"]
        })
    }

    #[test]
    fn schema_accepts_valid_instance() {
        assert!(validate(&sample_schema(), &json!({ "port": 67 })).is_ok());
    }

    #[test]
    fn schema_rejects_wrong_type() {
        let errs = validate(&sample_schema(), &json!({ "port": "not-an-int" })).unwrap_err();
        assert!(!errs.is_empty(), "expected a type validation error");
    }

    #[test]
    fn schema_rejects_missing_required_field() {
        assert!(validate(&sample_schema(), &json!({})).is_err());
    }
}
