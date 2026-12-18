; Single test function (@Test, @ParameterizedTest, @RepeatedTest, @TestFactory)
(source_file
  (class_declaration
    (type_identifier) @kotlin_class_name
    (class_body
      (function_declaration
        (modifiers
          (annotation
            [
              (user_type
                (type_identifier) @_annotation_name)
              (constructor_invocation
                (user_type
                  (type_identifier) @_annotation_name))
            ]))
        (simple_identifier) @run @kotlin_method_name
        (#match? @_annotation_name "^(Test|ParameterizedTest|RepeatedTest|TestFactory)$")))) @_
  (#set! tag kotlin-test))

; All tests in a class
(source_file
  (class_declaration
    (type_identifier) @run @kotlin_class_name
    (class_body
      (function_declaration
        (modifiers
          (annotation
            [
              (user_type
                (type_identifier) @_annotation_name)
              (constructor_invocation
                (user_type
                  (type_identifier) @_annotation_name))
            ]))
        (#match? @_annotation_name "^(Test|ParameterizedTest|RepeatedTest|TestFactory)$")))) @_
  (#set! tag kotlin-test-class))

; Single test function inside a @Nested inner class
(source_file
  (class_declaration
    (type_identifier) @kotlin_outer_class_name
    (class_body
      (class_declaration
        (modifiers
          (annotation
            (user_type
              (type_identifier) @_nested_annotation_name)))
        (type_identifier) @kotlin_class_name
        (class_body
          (function_declaration
            (modifiers
              (annotation
                [
                  (user_type
                    (type_identifier) @_annotation_name)
                  (constructor_invocation
                    (user_type
                      (type_identifier) @_annotation_name))
                ]))
            (simple_identifier) @run @kotlin_method_name
            (#match? @_annotation_name "^(Test|ParameterizedTest|RepeatedTest|TestFactory)$")))
        (#eq? @_nested_annotation_name "Nested")))) @_
  (#set! tag kotlin-test-nested))

; All tests in a @Nested inner class
(source_file
  (class_declaration
    (type_identifier) @kotlin_outer_class_name
    (class_body
      (class_declaration
        (modifiers
          (annotation
            (user_type
              (type_identifier) @_nested_annotation_name)))
        (type_identifier) @run @kotlin_class_name
        (class_body
          (function_declaration
            (modifiers
              (annotation
                [
                  (user_type
                    (type_identifier) @_annotation_name)
                  (constructor_invocation
                    (user_type
                      (type_identifier) @_annotation_name))
                ]))
            (#match? @_annotation_name "^(Test|ParameterizedTest|RepeatedTest|TestFactory)$")))
        (#eq? @_nested_annotation_name "Nested")))) @_
  (#set! tag kotlin-test-class-nested))

; All tests in an outer class containing @Nested inner classes
(source_file
  (class_declaration
    (type_identifier) @run @kotlin_class_name
    (class_body
      (class_declaration
        (modifiers
          (annotation
            (user_type
              (type_identifier) @_nested_annotation_name)))
        (class_body
          (function_declaration
            (modifiers
              (annotation
                [
                  (user_type
                    (type_identifier) @_annotation_name)
                  (constructor_invocation
                    (user_type
                      (type_identifier) @_annotation_name))
                ]))
            (#match? @_annotation_name "^(Test|ParameterizedTest|RepeatedTest|TestFactory)$")))
        (#eq? @_nested_annotation_name "Nested")))) @_
  (#set! tag kotlin-test-class))

; Kotest spec class (all 10 standard Kotest styles)
(source_file
  (class_declaration
    (type_identifier) @run @kotlin_class_name
    (delegation_specifier
      (constructor_invocation
        (user_type
          (type_identifier) @_kotest_spec)))) @_
  (#match? @_kotest_spec "^(FunSpec|ShouldSpec|BehaviorSpec|StringSpec|DescribeSpec|WordSpec|FreeSpec|FeatureSpec|ExpectSpec|AnnotationSpec)$")
  (#set! tag kotlin-test-class))

; Kotest test / test group (FunSpec, ShouldSpec, BehaviorSpec, DescribeSpec, FeatureSpec, ExpectSpec)
((call_expression
  (simple_identifier) @run @_kotest_fn
  (call_suffix
    (value_arguments
      (value_argument
        (string_literal
          (string_content) @kotlin_kotest_name)))
    (annotated_lambda))) @_
  (#match? @_kotest_fn "^(test|context|should|describe|it|given|Given|When|`when`|then|Then|and|And|feature|scenario|expect)$")
  (#set! tag kotlin-kotest-test))

; Kotest test / test group with .config(...) { ... }
((call_expression
  (navigation_expression
    (call_expression
      (simple_identifier) @run @_kotest_fn
      (call_suffix
        (value_arguments
          (value_argument
            (string_literal
              (string_content) @kotlin_kotest_name)))))
    (navigation_suffix
      (simple_identifier) @_kotest_cfg))
  (call_suffix
    (annotated_lambda))) @_
  (#match? @_kotest_fn "^(test|context|should|describe|it|given|Given|When|`when`|then|Then|and|And|feature|scenario|expect)$")
  (#eq? @_kotest_cfg "config")
  (#set! tag kotlin-kotest-test))

; Kotest StringSpec / FreeSpec / WordSpec leaf ("test name" { ... })
((call_expression
  (string_literal
    (string_content) @run @kotlin_kotest_name)
  (call_suffix
    (annotated_lambda))) @_
  (#set! tag kotlin-kotest-test))

; Kotest FreeSpec container ("group" - { ... })
((additive_expression
  (string_literal
    (string_content) @run @kotlin_kotest_name)
  "-"
  (lambda_literal)) @_
  (#set! tag kotlin-kotest-test))

; Kotest WordSpec container ("context" should { ... } / "context" When { ... })
((infix_expression
  (string_literal
    (string_content) @run @kotlin_kotest_name)
  (simple_identifier) @_kotest_word_op
  (lambda_literal)) @_
  (#match? @_kotest_word_op "^(should|Should|When|`when`)$")
  (#set! tag kotlin-kotest-test))

; Main function
((function_declaration
  (simple_identifier) @run
  (#eq? @run "main")) @_
  (#set! tag kotlin-main))
