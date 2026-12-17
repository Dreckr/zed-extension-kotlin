; Based on the nvim-treesitter highlighting, which is under the Apache license.
; See https://github.com/nvim-treesitter/nvim-treesitter/blob/f8ab59861eed4a1c168505e3433462ed800f2bae/queries/kotlin/highlights.scm
; Adapted for Zed theme captures and Kotlin 1.9/2.x syntax.

; Strings & Characters (placed early so expressions inside `${...}` retain full highlighting)
[
  (character_literal)
  (string_literal)
] @string

(character_escape_seq) @string.escape

; Regex literals
; - "[abc]?".toRegex()
(call_expression
  (navigation_expression
    (string_literal) @string.regex
    (navigation_suffix
      ((simple_identifier) @_function
        (#eq? @_function "toRegex")))))

; - Regex("[abc]?")
(call_expression
  ((simple_identifier) @_function
    (#eq? @_function "Regex"))
  (call_suffix
    (value_arguments
      (value_argument
        (string_literal) @string.regex))))

; - Regex.fromLiteral("[abc]?")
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
        (string_literal) @string.regex))))

; Identifiers
(simple_identifier) @variable

(interpolated_identifier) @variable

; `it` inside lambdas and `field` inside property accessors
; Placed before property/parameter/function captures so member names (`obj.field`)
; and parameter/call names (`fun f(field: Int)`, `it("test") {}`) keep their specific roles.
((simple_identifier) @variable.special
  (#any-of? @variable.special "it" "field"))

; `this` and `super` (target only the keyword so `super<Base>` keeps `@type` and `@Label` gets `@label`)
(this_expression
  [
    "this"
    "this@"
  ] @variable.special)

(this_expression
  (type_identifier) @label)

(super_expression
  [
    "super"
    "super@"
  ] @variable.special)

(super_expression
  (type_identifier) @label)

(class_parameter
  (simple_identifier) @property)

(class_body
  (property_declaration
    (variable_declaration
      (simple_identifier) @property)))

(enum_class_body
  (property_declaration
    (variable_declaration
      (simple_identifier) @property)))

; id_1.id_2.id_3: `id_2` and `id_3` are object properties
(_
  (navigation_suffix
    (simple_identifier) @property))

(enum_entry
  (simple_identifier) @constant)

(type_identifier) @type

((type_identifier) @type.builtin
  (#any-of? @type.builtin
    "Any" "Unit" "Nothing" "Number" "Byte" "Short" "Int" "Long" "UByte" "UShort" "UInt" "ULong"
    "Float" "Double" "Boolean" "Char" "CharSequence" "String" "StringBuilder" "Array" "ByteArray"
    "ShortArray" "IntArray" "LongArray" "UByteArray" "UShortArray" "UIntArray" "ULongArray"
    "FloatArray" "DoubleArray" "BooleanArray" "CharArray" "Iterable" "Collection"
    "MutableCollection" "Map" "Set" "List" "EmptyMap" "EmptySet" "EmptyList" "MutableMap"
    "MutableSet" "MutableList" "Sequence" "Pair" "Triple" "Result" "Regex" "Comparable"
    "Throwable" "Exception" "RuntimeException" "Annotation" "Enum"))

(package_header
  (identifier) @namespace)

(import_header
  (identifier
    (simple_identifier) @namespace))

(import_alias
  (type_identifier) @type)

(label) @label

; Function definitions
(function_declaration
  (simple_identifier) @function)

(getter
  "get" @function.builtin)

(setter
  "set" @function.builtin)

(secondary_constructor
  "constructor" @constructor)

(constructor_invocation
  (user_type
    (type_identifier) @constructor))

(anonymous_initializer
  "init" @constructor)

(parameter
  (simple_identifier) @variable.parameter)

(parameter_with_optional_type
  (simple_identifier) @variable.parameter)

; lambda parameters
(lambda_literal
  (lambda_parameters
    (variable_declaration
      (simple_identifier) @variable.parameter)))

; Named arguments: foo(bar = 1)
(value_argument
  (simple_identifier) @variable.parameter
  "=")

; Function & method calls
; function()
(call_expression
  (simple_identifier) @function)

; object.function() or object.property.function()
(call_expression
  (navigation_expression
    (navigation_suffix
      (simple_identifier) @function.method)))

; Infix calls: a to b, 1 until 10, "ctx" should { ... }
(infix_expression
  (simple_identifier) @function.method)

; Callable references: ::helper, Foo::bar
(callable_reference
  (simple_identifier) @function)

(callable_reference
  "class" @keyword)

(call_expression
  (simple_identifier) @function.builtin
  (#any-of? @function.builtin
    "arrayOf" "arrayOfNulls" "byteArrayOf" "shortArrayOf" "intArrayOf" "longArrayOf" "ubyteArrayOf"
    "ushortArrayOf" "uintArrayOf" "ulongArrayOf" "floatArrayOf" "doubleArrayOf" "booleanArrayOf"
    "charArrayOf" "emptyArray" "mapOf" "setOf" "listOf" "listOfNotNull" "emptyMap" "emptySet"
    "emptyList" "mutableMapOf" "mutableSetOf" "mutableListOf" "buildList" "buildMap" "buildSet"
    "buildString" "sequence" "sequenceOf" "print" "println" "error" "TODO" "run" "runCatching"
    "repeat" "lazy" "lazyOf" "enumValues" "enumValueOf" "assert" "check" "checkNotNull" "require"
    "requireNotNull" "with" "suspend" "synchronized"))

(call_expression
  (navigation_expression
    (navigation_suffix
      (simple_identifier) @function.builtin
      (#any-of? @function.builtin
        "let" "also" "apply" "run" "takeIf" "takeUnless" "use"))))

; Numbers & Booleans
[
  (real_literal)
  (integer_literal)
  (long_literal)
  (hex_literal)
  (bin_literal)
  (unsigned_literal)
] @number

[
  (null_literal)
  (boolean_literal)
] @boolean

; Keywords
[
  (class_modifier)
  (member_modifier)
  (function_modifier)
  (property_modifier)
  (platform_modifier)
  (variance_modifier)
  (parameter_modifier)
  (visibility_modifier)
  (reification_modifier)
  (inheritance_modifier)
] @keyword

[
  "if"
  "else"
  "when"
  "for"
  "while"
  "do"
  "try"
  "catch"
  "finally"
  "val"
  "var"
  "enum"
  "class"
  "object"
  "interface"
  "companion"
  "package"
  "import"
  "typealias"
  "fun"
  "by"
  "where"
] @keyword

(jump_expression
  [
    "return"
    "return@"
    "throw"
    "break"
    "break@"
    "continue"
    "continue@"
  ] @keyword)

(import_alias
  "as" @keyword)

(annotation
  "@" @attribute
  (use_site_target)? @attribute)

(annotation
  (user_type
    (type_identifier) @attribute))

(annotation
  (constructor_invocation
    (user_type
      (type_identifier) @attribute)))

(file_annotation
  "@" @attribute
  "file" @attribute
  ":" @attribute)

(file_annotation
  (user_type
    (type_identifier) @attribute))

(file_annotation
  (constructor_invocation
    (user_type
      (type_identifier) @attribute)))

; Operators & Punctuation
[
  "!"
  "!="
  "!=="
  "="
  "=="
  "==="
  ">"
  ">="
  "<"
  "<="
  "||"
  "&&"
  "+"
  "++"
  "+="
  "-"
  "--"
  "-="
  "*"
  "*="
  "/"
  "/="
  "%"
  "%="
  "?."
  "?:"
  "!!"
  "is"
  "in"
  "as"
  "as?"
  ".."
  "..<"
  "->"
  "&"
] @operator

(nullable_type
  (quest) @operator)

(wildcard_import) @operator

[
  "("
  ")"
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket

(type_parameters
  "<" @punctuation.bracket
  ">" @punctuation.bracket)

(type_arguments
  "<" @punctuation.bracket
  ">" @punctuation.bracket)

(super_expression
  "<" @punctuation.bracket
  ">" @punctuation.bracket)

[
  "."
  ","
  ";"
  ":"
  "::"
] @punctuation.delimiter

(string_literal
  (interpolation_identifier_start) @punctuation.special)

(string_literal
  (interpolation_expression_start) @punctuation.special
  (interpolation_expression_end) @punctuation.special)

; Comments (placed last so comments always win)
[
  (line_comment)
  (multiline_comment)
  (shebang_line)
] @comment

; KDoc. The grammar has no doc-comment node, unlike tree-sitter-rust, so the opening
; delimiter is what tells the two apart.
((multiline_comment) @comment.doc
  (#match? @comment.doc "^/\\*\\*"))
