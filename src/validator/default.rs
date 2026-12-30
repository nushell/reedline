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
    let mut escaped = false;

    for c in line.chars() {
        if in_quotes {
            // Brackets inside a quoted string are text, not syntax, and an
            // escaped quote does not end the string: `echo "("` and
            // `echo "a \" ("` are both complete lines
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_quotes = false;
            }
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
    use crate::ValidationResult;
    use rstest::rstest;

    #[rstest]
    #[case("(([[]]))", false)]
    #[case("(([[]]", true)]
    #[case("{[}]", true)]
    #[case("{[]}{()}", false)]
    fn test_incomplete_brackets(#[case] input: &str, #[case] expected: bool) {
        let result = incomplete(input);

        assert_eq!(result, expected);
    }

    #[rstest]
    #[case("echo \"(\"", ValidationResult::Complete)]
    #[case("echo \")\"", ValidationResult::Complete)]
    #[case("echo \"a \\\" (\"", ValidationResult::Complete)]
    #[case("echo \"(\" (", ValidationResult::Incomplete)]
    #[case("echo \"abc", ValidationResult::Incomplete)]
    #[case("echo (", ValidationResult::Incomplete)]
    fn test_validate_ignores_brackets_in_quotes(
        #[case] input: &str,
        #[case] expected: ValidationResult,
    ) {
        assert!(matches!(
            (DefaultValidator.validate(input), expected),
            (ValidationResult::Complete, ValidationResult::Complete)
                | (ValidationResult::Incomplete, ValidationResult::Incomplete)
        ));
    }
}
