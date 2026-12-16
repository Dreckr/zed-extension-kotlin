; Declarations & parameters
(variable_declaration
  (simple_identifier) @debug-variable)

(parameter
  (simple_identifier) @debug-variable)

(parameter_with_optional_type
  (simple_identifier) @debug-variable)

(class_parameter
  (simple_identifier) @debug-variable)

(catch_block
  (simple_identifier) @debug-variable)

(this_expression) @debug-variable

; Assignments & initializers
(property_declaration
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(destructuring_declaration
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(assignment
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(directly_assignable_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Expressions & control flow
(navigation_expression
  .
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(indexing_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(indexing_suffix
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

((value_argument
  (simple_identifier) @debug-variable .)
  (#not-match? @debug-variable "^[A-Z]"))

(spread_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(jump_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(if_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(when_subject
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(when_condition
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(while_statement
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(do_while_statement
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(for_statement
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(additive_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(multiplicative_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(comparison_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(equality_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(conjunction_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(disjunction_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(elvis_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(infix_expression
  .
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

((infix_expression
  (simple_identifier) @debug-variable .)
  (#not-match? @debug-variable "^[A-Z]"))

(range_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(prefix_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(postfix_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(parenthesized_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(collection_literal
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(check_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(as_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(function_body
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(control_structure_body
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(statements
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; String interpolation ($x and ${x})
(interpolated_identifier) @debug-variable

(interpolated_expression
  (simple_identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Scopes
(function_declaration) @debug-scope
(anonymous_function) @debug-scope
(secondary_constructor) @debug-scope
(anonymous_initializer) @debug-scope
(getter) @debug-scope
(setter) @debug-scope
(lambda_literal) @debug-scope
(control_structure_body) @debug-scope
(for_statement) @debug-scope
(catch_block) @debug-scope
(finally_block) @debug-scope
