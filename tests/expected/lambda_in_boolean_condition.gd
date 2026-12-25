func tick(windows: Array, t: float) -> void:
	if (
		windows.any(
			func(w):
				return t >= w[0] and t <= w[1],
		)
		or t == 0.0
	):
		print(t)


func wait(items: Array) -> void:
	while (
		items.is_empty()
		or items.all(
			func(item):
				return item == null,
		)
	):
		await get_tree().process_frame
