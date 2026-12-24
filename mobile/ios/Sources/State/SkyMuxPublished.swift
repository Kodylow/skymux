#if !canImport(Combine)
/// Stand-in so the view models also build and run their tests on Linux.
@propertyWrapper
public struct Published<Value> {
    public var wrappedValue: Value

    public init(wrappedValue: Value) {
        self.wrappedValue = wrappedValue
    }
}
#endif
