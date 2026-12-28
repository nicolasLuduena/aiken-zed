(definition_comment) @annotation

(type_struct
  "pub"? @context
  "opaque"? @context
  "type" @context
  (type_struct_inner
    (type_definition
      (type_identifier) @name))) @item

(type_struct_field
  (identifier) @name) @item

(type_enum
  "pub"? @context
  "opaque"? @context
  "type" @context
  (type_definition
    (type_identifier) @name)) @item

(type_enum_variant
  (type_identifier) @name) @item

(type_enum_variant
  (type_struct_inner
    (type_definition
      (type_identifier) @name))) @item

(type_alias
  "pub"? @context
  "opaque"? @context
  "type" @context
  (type_definition
    (type_identifier) @name)) @item

(constant
  "pub"? @context
  "const" @context
  (identifier) @name) @item

(function
  "pub"? @context
  "fn" @context
  (identifier) @name) @item

(validator
  "validator" @context
  (identifier) @name) @item

(validator_hook
  (identifier) @name) @item

(validator_fallback
  "else" @name) @item

(test
  "pub"? @context
  "test" @context
  (identifier) @name) @item

(benchmark
  "bench" @context
  (identifier) @name) @item
