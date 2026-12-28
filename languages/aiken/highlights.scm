; General identifiers (more specific rules below override these)
(identifier) @variable
(discard) @variable.special
(type_identifier) @type

; Modules and imports
(module) @module
(import
  alias: (identifier) @module)
(unqualified_import
  name: (identifier) @variable)
(unqualified_import
  name: (type_identifier) @type)
(unqualified_import
  alias: (identifier) @variable)
(unqualified_import
  alias: (type_identifier) @type)

; Type definitions, variants, and fields
(type_struct_field
  (identifier) @property)
(type_enum_variant
  (type_identifier) @constructor)
(type_enum_variant
  (type_struct_inner
    (type_definition
      (type_identifier) @constructor)))

; Functions, validators, tests, benchmarks, constants
(function
  "fn"
  (identifier) @function)
(validator
  "validator"
  (identifier) @type)
(validator_hook
  .
  (identifier) @function.method)
(test
  "test"
  (identifier) @function)
(benchmark
  "bench"
  (identifier) @function)
(constant
  "const"
  (identifier) @constant)

; Function parameters
(function_argument
  .
  (identifier) @variable.parameter)

; Function calls & field access
(call
  .
  (identifier) @function)
(field_access
  (field_identifier) @property)
(call
  (field_access
    (field_identifier) @function))
(call_argument
  .
  (identifier) @property
  ":")
(field_capture_element
  .
  (identifier) @property
  ":")
(value_entry
  key: (identifier) @property)

; Constructors in patterns & expressions
(match_pattern
  (type_identifier) @constructor)
(match_pattern_fields
  (type_identifier) @constructor)
(match_pattern
  (identifier) @module
  ".")
(match_pattern_fields
  (identifier) @module
  ".")
(type_definition
  (identifier) @module
  ".")

; Decorators (@tag, @list)
(decorator
  "@" @attribute
  (identifier) @attribute)

; Literals
(bool) @boolean
(int) @number
(string) @string
(bytes) @string.special
(bytearray_literal) @string.special
(curve_point) @string.special
(escape) @string.escape

; Comments
(comment) @comment
(definition_comment) @comment.doc
(module_comment) @comment.doc

; Keywords
[
  "use"
  "pub"
  "opaque"
  "type"
  "fn"
  "validator"
  "test"
  "bench"
  "const"
  "let"
  "expect"
  "when"
  "is"
  "if"
  "else"
  "trace"
  "fail"
  "error"
  "todo"
  "as"
  "via"
  "and"
  "or"
  "once"
] @keyword

; Operators & punctuation
[
  "!"
  "-"
  "+"
  "*"
  "/"
  "%"
  "=="
  "!="
  "<"
  "<="
  ">"
  ">="
  "&&"
  "||"
  "|>"
  "->"
  "|"
  "<-"
  "?"
  "="
] @operator

".." @punctuation.special

[
  "("
  ")"
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket

[
  ","
  "."
  ":"
] @punctuation.delimiter

(module
  "/" @punctuation.delimiter)
