func _test_case() -> void:
	var _node := get_node_or_null(
		"ExampleNodeWithALongNameToDemonstrateTheLineWrappingProblem"
	) as CharacterBody3D
	var _text := String(
		"This constructor fits within the limit, but adding a suffix exceeds it."
	) + " suffix"
	var _short_node := get_node_or_null("ExampleNode") as CharacterBody3D
	var _short_text := String("short") + " suffix"
	var _fit := String("This string and its suffix fit exactly on a line at the width.") + " suffix"
	var _nested := String(str("short")) + " suffix"
	var _right := String("This string is short enough to stay on one line.") + String(
		"A right-hand argument that is long enough to make this call wrap."
	)
