use crate::{ValidationResult, Validator};

/// A default validator which checks for mismatched quotes and brackets
pub struct DefaultValidator;

impl Validator for DefaultValidator {
    fn validate(&self, line: &str) -> ValidationResult {
        if incomplete(line) {
            ValidationResult::Incomplete
        } else {
            ValidationResult::Complete
        }
    }
}

fn incomplete(line: &str) -> bool {
    let mut balance: Vec<char> = Vec::new();
    let mut in_quotes = false;

    for c in line.chars() {
        if in_quotes {
            // Brackets inside a quoted string are text, not syntax. A
            // backslash is text as well, or `cd "C:\Users\"` would never end.
            in_quotes = c != '"';
        } else if c == '"' {
            in_quotes = true;
        } else if c == '{' {
            balance.push('}');
        } else if c == '[' {
            balance.push(']');
        } else if c == '(' {
            balance.push(')');
        } else if ['}', ']', ')'].contains(&c) {
            if let Some(last) = balance.last() {
                if last == &c {
                    balance.pop();
                }
            }
        }
    }

    in_quotes || !balance.is_empty()
}

#[cfg(test)]
mod test {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("(([[]]))", false)]
    #[case("(([[]]", true)]
    #[case("{[}]", true)]
    #[case("{[]}{()}", false)]
    #[case(r#"echo "(""#, false)]
    #[case(r#"echo "(" ("#, true)]
    #[case(r#"echo "abc"#, true)]
    #[case(r#"cd "C:\Users\""#, false)]
    fn test_incomplete(#[case] input: &str, #[case] expected: bool) {
        let result = incomplete(input);

        assert_eq!(result, expected);
    }
}
