mod assertion;
mod column_path_resolver;
mod evaluation;
mod query_parser;
mod test_file;
mod test_runner;

pub use test_runner::run;

#[cfg(test)]
mod evaluation_tests;
