"""Plane shapes for the geometry exercises."""


class Polygon:
    def __init__(self, sides):
        self.sides = sides

    def perimeter_length(self):
        return sum(self.sides)
