; Comments
([
  (line_comment)
  (multiline_comment)
] @injection.content
  (#set! injection.language "comment"))

; Regex literals: "[a-z]+".toRegex(), Regex("\\d+"), Regex.fromLiteral("a+b")
(call_expression
  (navigation_expression
    (string_literal
      (string_content) @injection.content)
    (navigation_suffix
      ((simple_identifier) @_function
        (#eq? @_function "toRegex"))))
  (#set! injection.language "regex")
  (#set! injection.combined))

(call_expression
  ((simple_identifier) @_function
    (#eq? @_function "Regex"))
  (call_suffix
    (value_arguments
      (value_argument
        (string_literal
          (string_content) @injection.content))))
  (#set! injection.language "regex")
  (#set! injection.combined))

(call_expression
  (navigation_expression
    ((simple_identifier) @_class
      (#eq? @_class "Regex"))
    (navigation_suffix
      ((simple_identifier) @_function
        (#eq? @_function "fromLiteral"))))
  (call_suffix
    (value_arguments
      (value_argument
        (string_literal
          (string_content) @injection.content))))
  (#set! injection.language "regex")
  (#set! injection.combined))

; IntelliJ @Language("...") annotation on properties (direct string or `.trimIndent()` / `.trimMargin()`)
(property_declaration
  (modifiers
    (annotation
      (constructor_invocation
        (user_type
          (type_identifier) @_ann .)
        (value_arguments
          (value_argument
            (string_literal
              (string_content) @injection.language))))))
  [
    (string_literal
      (string_content) @injection.content)
    (call_expression
      (navigation_expression
        (string_literal
          (string_content) @injection.content)))
  ]
  (#eq? @_ann "Language")
  (#not-any-of? @injection.language "RegExp" "regexp" "REGEXP")
  (#set! injection.combined))

(property_declaration
  (modifiers
    (annotation
      (constructor_invocation
        (user_type
          (type_identifier) @_ann .)
        (value_arguments
          (value_argument
            (string_literal
              (string_content) @_lang))))))
  [
    (string_literal
      (string_content) @injection.content)
    (call_expression
      (navigation_expression
        (string_literal
          (string_content) @injection.content)))
  ]
  (#eq? @_ann "Language")
  (#any-of? @_lang "RegExp" "regexp" "REGEXP")
  (#set! injection.language "regex")
  (#set! injection.combined))

; Language-hint comments (`// language=sql`, `// language=json`, etc.) immediately before a property
((line_comment) @_comment
  .
  (property_declaration
    [
      (string_literal
        (string_content) @injection.content)
      (call_expression
        (navigation_expression
          (string_literal
            (string_content) @injection.content)))
    ])
  (#match? @_comment "^//\\s*[Ll]anguage\\s*=\\s*[Ss][Qq][Ll]\\b")
  (#set! injection.language "sql")
  (#set! injection.combined))

((line_comment) @_comment
  .
  (property_declaration
    [
      (string_literal
        (string_content) @injection.content)
      (call_expression
        (navigation_expression
          (string_literal
            (string_content) @injection.content)))
    ])
  (#match? @_comment "^//\\s*[Ll]anguage\\s*=\\s*[Jj][Ss][Oo][Nn]\\b")
  (#set! injection.language "json")
  (#set! injection.combined))

((line_comment) @_comment
  .
  (property_declaration
    [
      (string_literal
        (string_content) @injection.content)
      (call_expression
        (navigation_expression
          (string_literal
            (string_content) @injection.content)))
    ])
  (#match? @_comment "^//\\s*[Ll]anguage\\s*=\\s*[Hh][Tt][Mm][Ll]\\b")
  (#set! injection.language "html")
  (#set! injection.combined))

((line_comment) @_comment
  .
  (property_declaration
    [
      (string_literal
        (string_content) @injection.content)
      (call_expression
        (navigation_expression
          (string_literal
            (string_content) @injection.content)))
    ])
  (#match? @_comment "^//\\s*[Ll]anguage\\s*=\\s*[Xx][Mm][Ll]\\b")
  (#set! injection.language "xml")
  (#set! injection.combined))

((line_comment) @_comment
  .
  (property_declaration
    [
      (string_literal
        (string_content) @injection.content)
      (call_expression
        (navigation_expression
          (string_literal
            (string_content) @injection.content)))
    ])
  (#match? @_comment "^//\\s*[Ll]anguage\\s*=\\s*[Yy][Aa]?[Mm][Ll]\\b")
  (#set! injection.language "yaml")
  (#set! injection.combined))

((line_comment) @_comment
  .
  (property_declaration
    [
      (string_literal
        (string_content) @injection.content)
      (call_expression
        (navigation_expression
          (string_literal
            (string_content) @injection.content)))
    ])
  (#match? @_comment "^//\\s*[Ll]anguage\\s*=\\s*[Rr][Ee][Gg][Ee][Xx][Pp]?\\b")
  (#set! injection.language "regex")
  (#set! injection.combined))

((line_comment) @_comment
  .
  (property_declaration
    [
      (string_literal
        (string_content) @injection.content)
      (call_expression
        (navigation_expression
          (string_literal
            (string_content) @injection.content)))
    ])
  (#match? @_comment "^//\\s*[Ll]anguage\\s*=\\s*[Gg][Rr][Aa][Pp][Hh][Qq][Ll]\\b")
  (#set! injection.language "graphql")
  (#set! injection.combined))

((line_comment) @_comment
  .
  (property_declaration
    [
      (string_literal
        (string_content) @injection.content)
      (call_expression
        (navigation_expression
          (string_literal
            (string_content) @injection.content)))
    ])
  (#match? @_comment "^//\\s*[Ll]anguage\\s*=\\s*[Cc][Ss][Ss]\\b")
  (#set! injection.language "css")
  (#set! injection.combined))
