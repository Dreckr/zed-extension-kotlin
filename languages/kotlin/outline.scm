(package_header
  "package" @context
  (identifier) @name) @item

(class_declaration
  (modifiers)? @context
  "enum"? @context
  "fun"? @context
  [
    "class"
    "interface"
  ] @context
  (type_identifier) @name) @item

(object_declaration
  "object" @context
  (type_identifier) @name) @item

(type_alias
  "typealias" @context
  (type_identifier) @name) @item

(enum_entry
  (simple_identifier) @name) @item

(function_declaration
  "fun" @context
  receiver: (receiver_type)? @context
  (simple_identifier) @name) @item

; Top-level and member properties only (excludes local val/var inside functions and blocks)
(source_file
  (property_declaration
    (binding_pattern_kind) @context
    receiver: (receiver_type)? @context
    (variable_declaration
      (simple_identifier) @name)) @item)

(source_file
  (property_declaration
    (binding_pattern_kind) @context
    (multi_variable_declaration
      (variable_declaration
        (simple_identifier) @name) @item)))

(class_body
  (property_declaration
    (binding_pattern_kind) @context
    receiver: (receiver_type)? @context
    (variable_declaration
      (simple_identifier) @name)) @item)

(class_body
  (property_declaration
    (binding_pattern_kind) @context
    (multi_variable_declaration
      (variable_declaration
        (simple_identifier) @name) @item)))

(enum_class_body
  (property_declaration
    (binding_pattern_kind) @context
    receiver: (receiver_type)? @context
    (variable_declaration
      (simple_identifier) @name)) @item)

(enum_class_body
  (property_declaration
    (binding_pattern_kind) @context
    (multi_variable_declaration
      (variable_declaration
        (simple_identifier) @name) @item)))

; Named companion object (e.g. `companion object Factory`)
(companion_object
  "companion" @context
  "object" @context
  (type_identifier) @name) @item

; Unnamed companion object (with body/delegation or bodyless)
(companion_object
  "companion" @context
  "object" @name
  .
  [
    (delegation_specifier)
    (class_body)
  ]) @item

(companion_object
  "companion" @context
  "object" @name .) @item

(secondary_constructor
  "constructor" @name) @item

(anonymous_initializer
  "init" @name) @item
