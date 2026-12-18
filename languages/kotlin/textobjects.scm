(function_declaration
  (function_body
    "{"
    (statements)? @function.inside
    "}")) @function.around

(function_declaration
  (function_body
    "="
    (_) @function.inside)) @function.around

(function_declaration) @function.around

(getter
  (function_body
    "{"
    (statements)? @function.inside
    "}")) @function.around

(getter
  (function_body
    "="
    (_) @function.inside)) @function.around

(getter) @function.around

(setter
  (function_body
    "{"
    (statements)? @function.inside
    "}")) @function.around

(setter
  (function_body
    "="
    (_) @function.inside)) @function.around

(setter) @function.around

(secondary_constructor
  "{"
  (statements)? @function.inside
  "}") @function.around

(secondary_constructor) @function.around

(anonymous_initializer
  "{"
  (statements)? @function.inside
  "}") @function.around

(anonymous_function
  (function_body
    "{"
    (statements)? @function.inside
    "}")) @function.around

(anonymous_function
  (function_body
    "="
    (_) @function.inside)) @function.around

(lambda_literal
  "{"
  (statements)? @function.inside
  "}") @function.around

(class_declaration
  (class_body
    "{"
    (_)* @class.inside
    "}")) @class.around

(class_declaration
  (enum_class_body
    "{"
    (_)* @class.inside
    "}")) @class.around

(class_declaration) @class.around

(object_declaration
  (class_body
    "{"
    (_)* @class.inside
    "}")) @class.around

(object_declaration) @class.around

(object_literal
  (class_body
    "{"
    (_)* @class.inside
    "}")) @class.around

(object_literal) @class.around

(companion_object
  (class_body
    "{"
    (_)* @class.inside
    "}")) @class.around

(companion_object) @class.around

(line_comment)+ @comment.around
(line_comment) @comment.inside
(multiline_comment) @comment.around @comment.inside
