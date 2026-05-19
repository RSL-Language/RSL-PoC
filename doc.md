# RSL 语言参考

本文是 RSL 语言所有 surface 特性的完整参考。RSL 在表面上对齐 Rust 的大多数构造,但采用点路径 (`Type.method`、`Enum.Variant`)、隐式 `Int`/`Float` 默认类型、显式 `where` 区域约束等少量差异。本文档对应当前实现 (rsl_abi v3, schema v12, language v5)。

> v5 状态:rsl_abi 升级到 v3 —— 引入 `SValue` 动态值 wire 形式,支持泛型 ADT / trait / impl 跨 cdylib 边界;新增 `std.ops` / `std.iter` / `std.fmt` / `std.option` / `std.result` 五个标准库 cdylib(Rust Extension);六形态 Range 表达式(`a..b` / `a..=b` / `a..` / `..b` / `..=b` / `..`);完整 Rust 风格 format 子系统(`[[fill]align][sign]['#']['0'][width]['.'precision][type]` 全语法 + `format()` + f-string 降级)。

约定:
- 标识符以 `name` 包裹。
- 「点路径」即所有命名空间访问 (静态方法、枚举变体、关联函数、关联类型) 都用 `.`,不存在 `::`。
- 缩进示例使用 4 空格。

---

## 1. 词法

### 1.1 关键字

```
fn      let      mut      return   if       else
while   loop     break    continue true     false
import  from     as       pub      struct   enum
trait   impl     match    in       for      move
where   self     Self
```

`type`、`use`、`unsafe`、`async`、`dyn`、`box`、`crate` 在源代码层 **不是** 关键字 (`type` 仅作为 trait/impl 块内的关联类型语法形式)。

### 1.2 标识符与字面量

- 标识符: `[A-Za-z_][A-Za-z0-9_]*`。
- 整数字面量: `0`, `42`, `-7`, `1_000_000`。支持进制前缀 `0x` / `0X` (十六进制)、`0o` / `0O` (八进制)、`0b` / `0B` (二进制),例如 `0xFF`、`0o755`、`0b1010`。`_` 可作数字分隔符,出现在数字间任意位置,解析时被忽略。
- 浮点字面量: `1.0`, `3.14`, `1_000.5`。无指数 (`e`) 记号;`_` 同样可用作分隔符。
- 布尔: `true` / `false`。
- 字符: `'x'` (单个 Unicode 标量),含转义 `'\n'` `'\r'` `'\t'` `'\0'` `'\\'` `'\''` `'\"'`;其它 `'\c'` 形式取反斜杠后的字符本身。
- 字符串: `"hello"`,转义同上。
- F-string: `f"name = {n}"` —— 大括号内任意表达式;`{{` / `}}` 用于字面大括号。支持完整 Rust 风格格式说明符 `{ EXPR : SPEC }`,与 `format()` 共用同一格式引擎,见 §5.9 / §9.3。
- 生命周期记号: `'a`、`'static`。词法器三字符前瞻区分字符与生命周期。

### 1.3 注释

```
// 单行注释
/* 块注释 */
```

块注释 `/* */` 不可嵌套。

### 1.4 运算符与标点

```
+  -  *  /  %     算术
== != <  <= > >=  比较
&& ||  !          短路逻辑
& | ^ << >>      位运算
&  & mut         共享 / 可变借用
=  += -= *= /= %= &= |= ^= <<= >>=   赋值 + 复合赋值 (v3)
->                函数返回类型箭头
=>                match 分支箭头
.                 字段、方法、关联函数、变体路径
..  ..=           range 构造,六形态 (`a..b` / `a..=b` / `a..` / `..b` / `..=b` / `..`)
?                 try-传播 (基于 std 的 Try / FromResidual)
,  ;  :  @         分隔与未来扩展
( ) { } [ ]      括号
```

`*expr` 显式解引用 (v3, P4) —— 读 `&T` 或 `&mut T`,写需要 `&mut T`。字段/方法访问的 auto-deref 仍然可用。

---

## 2. 模块文件结构

每个 `.rsl` 文件是一个模块,模块由两部分组成:

1. **顶层语句块** (`top_level`): 任意 `let` / 表达式语句。**这部分在模块加载时执行,也在被 `import` 时执行**(import 缓存命中后仅返回快照,不重新执行)。
2. **条目** (`items`): `fn` / `struct` / `enum` / `trait` / `impl` / `import` / `from import`。

```rsl
// 顶层语句
let greeting = "hello";
print(greeting);

// 条目 (顺序无关,但同一种类按出现顺序处理)
fn main() {
    print("from main");
}

struct Point { x: Int, y: Int }
```

如果定义了 `fn main`,直接运行此文件会:先执行 `top_level`,再调用 `main()`。被 `import` 的模块只执行 `top_level`。

### 2.1 import / from-import

```rsl
import .foo                  // 相对路径,绑定名 `foo` 为模块值
import .a.b.c as deep        // 相对路径 + 别名
import alpha                 // bare 路径,经 lockfile / 注册表解析

from .foo import { x, y }              // 把 x、y 引入当前作用域
from .foo import { x as bar }          // 重命名
from .foo import { a, b } as group     // 绑定一个合成命名空间 `group`
from .foo import *                     // 引入所有 `pub` 项
```

- 相对路径以 `.` 开头,按目录解析:`.a.b` → `./a/b.rsl`。
- bare 路径不带 `.`,经 `Project.lock` 或全局 registry 解析,可指向 dylib / rcompiled / 源码模块。
- `pub` 修饰符仅作用于条目和顶层 `let` 绑定,缺省 = 私有。

#### 跨模块类型检查

`from import` 引入的名字会按导出模块的**真实签名**做静态类型检查 —— 用错参数类型、
参数个数,或把导入的 `pub let` 常量用在不兼容的类型上,都会在编译期报错并同时定位
到「导出源 + 引用点」。

#### 导出语义:值快照

跨模块导出的是**导出时刻的值快照**,不是共享可变绑定:

```
// lib.rsl
pub let COUNTER = 0;
pub fn bump() { /* 改写本模块的 COUNTER */ }
```

被 `import` 的模块拿到的 `COUNTER` 是导出那一刻的值;源模块后续对该绑定的写入
**对导入方不可见**。这与 Rust「跨 crate 的 `static` 不可观察后续写入」一致 ——
导出用于共享*定义与初始值*,不用于共享*可变状态*。需要跨模块可变状态时,应显式
传递 `&mut` 引用。

---

## 3. 项 (Items)

### 3.1 `fn`

```rsl
fn name<'a, 'b: 'a, T, U>(p1: T, p2: &'a U) -> T where 'b: 'a {
    p1
}

// v4: 默认参数。带默认值的形参必须尾置。
fn greet(name: str, greeting: str = "hi", excited: Bool = false) -> str { /* ... */ }
```

- 泛型参数:`<'lifetimes..., types...>`,两类可混合声明,源序解析。
- where 子句:仅支持 `'a: 'b`(生命周期 outlives)。`T: Bound` 形式以 trait bound 表达,目前 trait bound 仅作类型检查软约束,未走 monomorphization。
- 返回类型缺省 = `Unit` (即 `()`)。
- 函数体是一个块表达式,trailing 表达式作为返回值;`return expr;` 可在任何位置显式返回。
- **默认参数 (v4)**:`name: Type = EXPR` 把缺省值附在形参声明。默认值在被调函数的 module env 下求值,不能引用其它形参。带默认值的参数必须连续置于参数列表尾部;在它后面出现的非默认形参 → E0083。
- 调用点**命名实参 (v4)**:`f(name = value)`。命名实参须跟在所有位置实参之后(否则 E0083 / E0142)。同一形参同时被位置与命名填充 → E0142(duplicate)。未知形参名 → E0142(unknown)。必填位未填(且无默认值)→ E0142(missing)。
- 命名 / 默认参数仅对自由 `fn` 调用生效;**方法调用** / 闭包 / dylib FFI / 内置 `print` 等保持位置参数(命名实参在这些路径会被运行时拒绝)。

### 3.2 `struct`

```rsl
struct Unit;                            // 单元
struct Tup(Int, Float);                 // 元组结构体
struct Rec { x: Int, y: Int }           // 记录结构体
struct Gen<T, U> { head: T, tail: U }   // 泛型
struct Holder<'a, T> { r: &'a T }       // 生命周期参数
```

- 元组字段以 `.0` / `.1` 访问。
- 记录字段以 `.name` 访问。
- 单元结构体直接以裸名构造:`let u = Unit;`。

### 3.3 `enum`

```rsl
enum Color { Red, Green, Blue }                       // 单元变体
enum Shape { Circle(Float), Square(Float, Float) }    // 元组变体
enum Msg   { Quit, Move { x: Int, y: Int } }          // 记录变体
enum Option<T> { None, Some(T) }                      // 泛型 (Option/Result 由 std 提供,见 §13)
```

构造与匹配 **始终走点路径**:`Color.Red`、`Shape.Circle(1.0)`、`Option.Some(42)`。裸变体名也可作为表达式 (`Red`),但点路径是规范形式。

### 3.4 `trait`

```rsl
trait Show {
    fn show(self) -> str;
}

trait Greet: Show {                  // 继承 (必须先实现 Show 才能 impl Greet)
    fn greet(&self) -> str;
    fn shout(&self) -> str {         // 默认方法体
        self.greet()
    }
}

trait Iterator {                     // 关联类型
    type Item;
    fn next(&mut self) -> Option<Self.Item>;
}

trait Container {                    // GAT
    type Bucket<U>;
    fn store<U>(self, x: U) -> Self.Bucket<U>;
}
```

- 关联类型用 `type Name [<gens>] [: Bounds];` 声明。
- GAT 在引用处用 `Self.Bucket<U>` 或 `T.Bucket<U>` 形式。
- 默认方法体:`impl` 不重写某方法时回落到 trait 的默认体。

### 3.5 `impl`

```rsl
impl Point {                          // 固有 impl (inherent)
    fn new(x: Int, y: Int) -> Point {
        Point { x, y }
    }
    fn x(&self) -> &Int { &self.x }
}

impl Show for Point {                 // trait impl
    fn show(self) -> str { "point" }
}

impl<T> Container for Box<T> {        // GAT 绑定
    type Bucket<U> = Pair<T, U>;
    fn store<U>(self, x: U) -> Pair<T, U> { Pair(self.0, x) }
}
```

- 一个 ADT 可有多个 inherent impl 与多个 trait impl,但同一 `(Trait, ADT)` 对仅允许一次 (E0119)。
- 方法接收者:`self` / `&self` / `&mut self`;无 self = 关联函数,通过 `Type.method(...)` 调用。
- 调用规则:**`obj.method()`** 可调用 self / &self / &mut self 方法 **和** 关联函数;**`Type.method()`** 只允许关联函数,不能调用带 self 签名的方法 (E0599)。

---

## 4. 语句

```rsl
let x = 1;                  // 不可变绑定 (类型推断)
let x: Int = 1;             // 显式注解
let mut x = 1;              // 可变绑定
let mut x: Int = 1;
let (a, b) = pair;          // 解构 (let 模式)
let Some(v) = opt else {    // let-else,失败分支必须发散
    return;
};

pub let y = 2;              // 顶层 pub 绑定 (仅在顶层有意义)

expr;                       // 表达式语句 (丢弃值)
expr                        // 块的 trailing 表达式 = 块值
```

所有 `let` 都允许 `mut`、注解、解构、`else`。`let-else` 的 else 分支必须发散 (含 `return`、`break`、`continue`、`panic` 等);否则报错。

---

## 5. 表达式

每个表达式都有类型与值。控制流也是表达式。

### 5.1 字面量与原子

- 整数 / 浮点 / 布尔 / 字符 / 字符串 / f-string
- 标识符路径: `name`、`Type.method`、`Enum.Variant`
- 元组: `(a, b, c)`、单元 `()`
- 括号: `(expr)`

### 5.2 字段、方法、调用

```rsl
p.x           // 字段访问
t.0           // 元组字段
obj.method(x) // 方法调用 (含 auto-deref + autoborrow)
Type.fn(x)    // 关联函数
f(args)       // 普通函数 / 闭包调用
```

Auto-borrow 规则:被解析的方法 self_kind 为 `Shared` / `Mut` 时,接收者表达式按需自动包裹 `&` / `&mut`,匹配 rustc method-call autoref 规则。

### 5.3 构造

```rsl
Point { x: 1, y: 2 }            // 记录字面量
Pair(1, 2)                      // 元组结构体调用
Unit                            // 单元
Color.Red                       // 单元变体
Shape.Circle(1.0)               // 元组变体
Msg.Move { x: 1, y: 2 }         // 记录变体
Some(7)                         // prelude 变体 (Option 已在 scope)
Option.Some(7)                  // 同上,点路径
```

字段 shorthand `Point { x, y }` 等同 `Point { x: x, y: y }`。

### 5.4 借用与解引用

```rsl
&x          // 共享借用
&mut x      // 可变借用
```

无显式 `*` 解引用语法;字段访问与方法调用通过 auto-deref 穿透。`&` 后的表达式必须是 place (本地、字段、`*r` 暂未实现)。

### 5.5 赋值

```rsl
x = 5;            // 重新赋值 (要求 binding 是 mut)
s.field = 5;      // 字段写入 (要求根 binding 是 mut,且路径不穿过共享引用)
*ref_mut = 5;     // 通过 &mut 写入
arr[i] = 5;       // 索引写入 (Index 由 trait 暴露,运行时按 Place 解析)

// 复合赋值 (v3)
x += 5;  x -= 5;  x *= 5;  x /= 5;  x %= 5;
x &= 5;  x |= 5;  x ^= 5;  x <<= 2;  x >>= 1;
```

`=` 返回 `()`。复合赋值 (v3) 在算术/位运算十种基础形式上等价于
`target = target <op> value`,但 place 只解析一次,避免重复求值。用户
ADT 上,复合赋值会路由到对应的方法 (`add` / `sub` / `bitand` / ...),
与二元运算重载共享一张表 (§9.4)。

### 5.6 一元 / 二元运算

```rsl
-x        !b
a + b   a - b   a * b   a / b   a % b
a == b  a != b  a < b   a <= b  a > b   a >= b
a && b  a || b
```

逻辑运算 `&&` / `||` 短路求值,只对 `Bool` 生效,不可重载。
其余运算 (包括 `==`/`!=`) 对用户 ADT 走 trait 重载:`a OP b` ⇒ 解析为 trait 方法 `add` / `sub` / `mul` / `div` / `rem` / `eq` / `ne` / `lt` / `le` / `gt` / `ge`。一元 `-` / `!` 暂不重载。

### 5.7 控制流 (全部是表达式)

```rsl
if cond { ... } else { ... }                  // 两侧类型必须一致
if cond { ... }                               // 无 else 时类型必须为 ()
if let PAT = EXPR { ... } else { ... }        // v3 起,desugar 到 match
match x { p1 => e1, p2 if g => e2, _ => e3 }  // 守卫可选,_ 匹配任意

while cond { ... }                            // 类型 ()
while let PAT = EXPR { ... }                  // v3,desugar 到 loop+match+break
for NAME in EXPR { ... }                      // 迭代任意 Iterator;range 见 §5.10
loop { ... break v; }                         // break 携带值 → loop 类型
break;  break v;                              // 退出最近 loop
continue;                                     // 下一轮
return;  return v;                            // 退出函数体

expr?                                         // try-传播 (Try / FromResidual)

{ stmt; stmt; trailing_expr }                 // 块表达式
```

`while`/`loop`/`break`/`continue`/`return` 都是发散位置,允许出现在 trailing 位置(类型 `Never`,与任意类型兼容)。

#### 5.7.1 `for x in EXPR`

for 循环的头部接受任意迭代器表达式:

```rsl
let mut sum: Int = 0;
for i in 0..10  { sum = sum + i; }     // range 字面量,半开 0..9
for i in 1..=10 { sum = sum + i; }     // range 字面量,闭区间 1..10

// 任意 `fn next(&mut self) -> Option<T>` 类型也可驱动:
struct Counter { val: Int, limit: Int }
impl Counter {
    fn next(&mut self) -> Option<Int> { /* ... */ }
}
for x in Counter { val: 0, limit: 3 } { print(x); }
```

- v5 起,**所有** for 头部表达式在解析期统一 desugar 为:
  ```
  { let mut __it = EXPR;
    loop { match __it.next() {
        Some(NAME) => { BODY }
        _          => break
    } } }
  ```
  range 字面量没有计数器快路径 —— `Range` / `RangeInclusive` /
  `RangeFrom` 与其它任何类型走完全相同的路径。`next()` 通过
  method-resolve 分派,命中 `std.iter` 为这三种 range 提供的
  `Iterator` impl,或用户类型上任何符合 `fn next(&mut self) ->
  Option<T>` 签名的 inherent / trait 方法。`Iterator` 不是语言内置
  trait —— 它来自 `std.iter`(§13),由 prelude 清单引入。
- 绑定名当前仍是简单标识符 (`for x in ...`),不接受模式;range 边界须
  求值为 `Int`。
- 不可迭代的 range(`RangeTo` / `RangeToInclusive` / `RangeFull`,见
  §5.10)没有 `Iterator` impl,放进 for 头部会因找不到 `next` 报错。

#### 5.7.2 `expr?`

`?` 基于 `Try` / `FromResidual` trait。这两个 trait 不再是语言内置 ——
它们来自 `std.ops`,经 prelude 清单引入(§9.2 / §13)。`expr?` 是下式
的语法糖:

```
match Try.branch(expr) {
    ControlFlow.Continue(v) => v,
    ControlFlow.Break(r)    => return FromResidual.from_residual(r),
}
```

```rsl
fn double(o: Option<Int>) -> Option<Int> {
    let v = o?;
    Some(v * 2)
}

// 用户类型只要实现 `Try`(给出 `branch`)即可被 `?` 接管:
impl Try for MyType {
    type Output = Int;
    type Residual = MyErr;
    fn branch(self) -> ControlFlow<MyErr, Int> { /* ... */ }
}
```

类型规则(§7 的类型检查器)—— v5 起 `?` **纯粹**由 trait 驱动,没有
`Option` / `Result` 硬编码快路径:
- 解析操作数类型上的 `branch` 方法(即要求它实现 `Try`),要求返回
  `ControlFlow<R, C>`,结果类型 = `C`。`Option` / `Result` 与用户
  类型一样,靠各自在 `std` 里的 `impl Try` 满足这一点。
- 再在**外层 fn 返回类型**上解析 `from_residual`(即要求它实现
  `FromResidual`),校验其形参类型接受残值 `R`。
- 操作数找不到 `branch`、`branch` 不返回 `ControlFlow`、或外层返回
  类型未实现 `FromResidual` → E0720。

运行时(`eval_try`):求值操作数后,**所有**类型(`Option` / `Result`
在内)统一走 `branch()` → 得到 `ControlFlow`:`Continue(v)` 求值为
`v`,`Break(r)` 触发 `return r;`(残值结构上即外层返回类型所需的
形态)。每个 std 类型各自携带 `FromResidual` impl;跨类型残值需用户
在外层返回类型上提供对应的 `FromResidual` impl。

### 5.8 闭包

```rsl
|x| x + 1                          // 单参数,简形
|x, y| { let s = x + y; s }        // 多参数 + 块体
| | 42                              // 零参数
move |x| state + x                 // 强制按值捕获 (move)
move fn name(x: Int) -> Int { x }  // 命名 fn 闭包 (在 trait 闭包参数 / 递归处有用)
```

捕获模式由借用检查器按使用模式分类:`Move` (move 字面量或被消耗的捕获) > `Mut` (写入 / `&mut self` 方法接收者) > `Shared`。闭包值在运行时持有 `HashMap<SymbolId, ValueCell>`,非 move 与外层共享 cell。

### 5.9 F-string

```rsl
let n = 7;
print(f"n = {n}, square = {n * n}");
print(f"hex = {n:#06x}, pad = {n:>8}");
```

`{...}` 段内可放任意表达式;`{ EXPR : SPEC }` 携带格式说明符。`{{` /
`}}` 表达字面大括号。

v5 起,f-string **不是独立的 AST 节点** —— parser 在**解析期**把它直接
降级为一个 `format(...)` 调用:文本段拼成模板字符串(其中字面 `{` /
`}` 转义为 `{{` / `}}`),每个插值段在模板里留下 `{}` / `{:SPEC}`
占位符并把表达式收进实参。例如:

```rsl
f"a={x} b={y:?}"
// 完全等价于(且解析后就是):
format("a={} b={:?}", x, y)
```

因此 f-string 与 `format()`(§9.3)不只是语义等价 —— 它就是 `format()`
调用。模板支持完整 Rust 风格 format 子语言
`[[fill]align][sign]['#']['0'][width]['.'precision][type]` 和九种格式
trait,完整规范见 §9.3。spec 解析错误(未知类型字符、空精度等)产生
运行时错误。

### 5.10 Range 表达式

range 表达式有六种表面形态,各自构造 `std.ops` 中的一个 ADT:

| 写法 | 构造的类型 | 字段 |
|---|---|---|
| `a..b` | `Range<T>` | `{ start, end }` |
| `a..=b` | `RangeInclusive<T>` | `{ start, end }` |
| `a..` | `RangeFrom<T>` | `{ start }` |
| `..b` | `RangeTo<T>` | `{ end }` |
| `..=b` | `RangeToInclusive<T>` | `{ end }` |
| `..` | `RangeFull` | (单元) |

```rsl
let r  = 0..5;        // Range<Int>
let s  = 1..=3;       // RangeInclusive<Int>
let f  = 10..;        // RangeFrom<Int>
let t  = ..5;         // RangeTo<Int>
let ti = ..=5;        // RangeToInclusive<Int>
let fu = ..;          // RangeFull
```

- `..` / `..=` 是独立的中缀 / 前缀运算符,优先级在 `||` 与 `&&` 之间
  (低于比较运算,高于逻辑或)。
- 有端点的两端类型必须可统一。
- `a..=` 与 `..=`(`..=` 后无 end)是解析错误。
- `Range` / `RangeInclusive` / `RangeFrom` 由 `std.iter` 提供 `Iterator`
  impl,可放进 `for x in EXPR` 头部(§5.7.1)。`RangeTo` /
  `RangeToInclusive` / `RangeFull` **没有** `Iterator` impl —— 迭代它们
  会报错。
- 六个 Range 类型都是 `std.ops` 的 ADT,见 §13。

---

## 6. 模式 (Patterns)

```rsl
_                          // 通配
42                         // 整数字面量
true / false               // 布尔字面量
'a'                        // 字符
"str"                      // 字符串
name                       // 绑定 (自动 mut/imm 由 let 决定)
mut name                   // 强制可变绑定
Color.Red                  // 单元变体
Shape.Circle(r)            // 元组变体解构
Msg.Move { x, y }          // 记录变体解构
Point { x, y: 0, .. }      // 结构体解构,`..` 忽略剩余
(a, b, c)                  // 元组解构
p1 | p2                    // or 模式 (任一匹配)
Some(0) | Some(1)          // or + 解构
```

模式出现在:`let`、`let-else`、`match` arm、函数参数(只限 `name` 与 `mut name`)。

`match` 必须穷尽 (E0004)。`or` 模式的两侧绑定必须完全一致(每个名字、每个类型)。

---

## 7. 类型 (Types)

### 7.1 原始类型

| 写法 | 描述 |
|---|---|
| `Int` | 默认整型 (`i64`) |
| `i8` `i16` `i32` `i64` `i128` `isize` | 有符号 |
| `u8` `u16` `u32` `u64` `u128` `usize` | 无符号 |
| `Float` | 默认浮点 (`f64`) |
| `f32` `f64` | 浮点 |
| `Bool` / `bool` | 真假 |
| `char` | 32 位 Unicode 标量 |
| `str` | 堆字符串 (所有权) |
| `()` 或 `Unit` | 单元 |
| `!` 或 `Never` | 发散 (子类型于一切) |

整数 / 浮点字面量先创建 `Default` 类,缺约束下回落为 `i64`/`f64`。两个具体宽度需精确匹配。

### 7.2 复合

```rsl
(T, U, V)                   // 元组
&T  &'a T                   // 共享引用
&mut T  &'a mut T           // 可变引用
fn(T, U) -> V               // 函数指针类型
```

数组 / 切片类型暂未在 surface 暴露 (M-stage 计划)。

### 7.3 用户类型

```rsl
Adt<T, U>                   // 结构体 / 枚举
Self                        // impl/trait 内的接收者占位符
Self.AssocName              // 关联类型投影 (点路径)
T.AssocName                 // 通过类型参数投影
Self.GAT<X>                 // GAT 投影
```

### 7.4 引用 & 生命周期

- 区域 (Region) 类型: `'static` / `'a` (Bound) / Free / Var / Erased。Erased 表示编译期未跟踪 (顶层借用、内部值)。
- elision rule 4:`&self` 方法返回类型中所有未显式声明的引用区域,自动绑定到接收者区域。
- where 子句 `'a: 'b` 在调用边界被验证。违反 → E0623。
- variance 由编译期 fixed-point 推断:`&T` 协变,`&mut T` 不变,`Fn` 参数逆变 / 返回协变,ADT 按字段位置贡献。

---

## 8. 借用检查与所有权

借用检查器在类型推断后运行:

- **移动语义**: 非 `Copy` 值在传递 / 模式绑定 / 返回时按值发生移动;使用已移动的绑定 → E0382。
- **共享借用**: `&x` 允许同一 place 上任意多个 Shared,但与 Mut 互斥。
- **可变借用**: `&mut x` 独占 place 与其所有前缀/后缀路径。
- **字段级 disjoint borrows**: `&mut s.a` 与 `&mut s.b` 可并存(字段路径不重叠)。
- **两段借用**: 形如 `v.push(v.len())` 允许临时降级,被调用方期间 receiver 视为 reserved。
- **闭包捕获**: 按 lub(Move > Mut > Shared) 计算每个自由变量的捕获模式,在闭包字面量 span 触发借用 / 移动。
- **生命周期**: 由 OutlivesEnv 上的有向图判定。声明的 `where 'a: 'b` 进入图作假设;subtype 在 `&T` 上记录边作约束;调用边界 / 函数返回点是验证点。

`mut` 出现位置:
- 绑定: `let mut x`
- 方法接收者: `&mut self`
- 引用类型: `&mut T`
- 模式: `mut name`

---

## 9. 内置 / Prelude

### 9.1 内置函数

| 函数 | 签名 | 行为 |
|---|---|---|
| `print` | `fn(...) -> ()` 变参 | 在 stdout 打印,默认以空格分隔每个参数 |
| `eprint` | `fn(...) -> ()` 变参 | 在 stderr 打印,格式同 print |
| `dbg` | `fn(...) -> ()` 变参 | 在 stderr 打印,返回首个参数 |
| `panic` | `fn(...) -> !` 变参 | 在 stderr 打印,中断进程 (退出码 1) |
| `assert` | `fn(Bool)` | false → panic("assertion failed") |
| `format` | `fn(str, ...) -> str` 变参 | 按模板渲染参数,返回 `str`(见 §9.3) |

- `panic(...)` 的求值类型是 `!`(`Never`)—— 它发散,因此与任意期待
  类型兼容(例如可放在 dylib stub 体的 trailing 位置)。
- `print` / `eprint` / `dbg` 仍用临时的「Display 友好打印」把参数转字符串
  —— `Int`/`Float`/`Bool`/`char`/`str` 直接显示;ADT 用调试形式(例如
  `Some(7)`、`Point { x: 1, y: 2 }`、`&42`)。真正的格式引擎是 `format`
  (§9.3),f-string 与之共用同一引擎。

### 9.2 Prelude 类型与 trait

> **v5 重要变更**:`Option` / `Result` / `Range*` / `ControlFlow`,以及
> `Try` / `FromResidual` / `Iterator` / `Display` 等 trait,**不再是语言
> 核心内置**。语言核心已彻底拆除内置合成(`rsl-types` 不再向每个模块
> 注入它们)。它们现在全部是 `std` 标准库 cdylib 的导出项(§13),经
> **prelude 清单**(§9.3)注入每个用户模块的作用域。在用户代码中写法
> 不变 —— `Some(x)`、`a..b`、`o?` 仍然照旧;变的只是它们的*出处*。

#### Prelude 类型

下列类型经 prelude 清单在每个用户模块自动可见,无需显式 import。它们
的定义都在 `std`(`std.option` / `std.result` / `std.ops`):

```rsl
enum Option<T> { None, Some(T) }                  // std.option
enum Result<T, E> { Ok(T), Err(E) }               // std.result
struct Range<T> { start: T, end: T }              // std.ops
struct RangeInclusive<T> { start: T, end: T }     // std.ops
struct RangeFrom<T> { start: T }                  // std.ops
struct RangeTo<T> { end: T }                      // std.ops
struct RangeToInclusive<T> { end: T }             // std.ops
struct RangeFull;                                 // std.ops
enum ControlFlow<B, C> { Continue(C), Break(B) }  // std.ops
```

构造与匹配点路径形式:`Option.Some(x)`、`Option.None`、`Result.Ok(v)`、
`Result.Err(e)`、`ControlFlow.Continue(v)`、`ControlFlow.Break(r)`。在
不冲突时也接受裸名 `Some(x)`。六个 Range 类型通常由 range 表达式
`a..b` / `..` 等隐式构造(§5.10)。

#### Prelude trait

下列 trait 同样来自 `std`,经 prelude 清单可见。用户类型
`impl Trait for MyType { ... }` 即生效;`Option` / `Result` / `Range`
等 std 类型的 impl 由对应 std cdylib 直接提供(`std.option` /
`std.result` 携带各自的 `Try` / `FromResidual` impl,`std.iter` 携带
Range 的 `Iterator` impl)。

```rsl
// std.ops
trait Try {
    type Output;
    type Residual;
    fn branch(self) -> ControlFlow<Self.Residual, Self.Output>;
}
trait FromResidual<R> {
    fn from_residual(residual: R) -> Self;
}
trait Add<Rhs> { type Output; fn add(self, rhs: Rhs) -> Self.Output; }  // Sub/Mul/Div/Rem 同形

// std.iter
trait Iterator {
    type Item;
    fn next(&mut self) -> Option<Self.Item>;
}
trait IntoIterator {
    type Item; type Iter;
    fn into_iter(self) -> Self.Iter;
}
trait DoubleEndedIterator: Iterator {       // 继承 Iterator
    fn next_back(&mut self) -> Option<Self.Item>;
}

// std.fmt —九个格式 trait,统一签名 `fn fmt(&self, f: Formatter) -> str`
trait Display { fn fmt(&self, f: Formatter) -> str; }
trait Debug   { fn fmt(&self, f: Formatter) -> str; }
// LowerHex / UpperHex / Binary / Octal / Pointer / LowerExp / UpperExp 同形
```

- `Try` / `FromResidual` 驱动 `?`(§5.7.2)。
- `Iterator` 驱动迭代器式 `for x in EXPR`(§5.7.1)。
- 九个格式 trait 驱动 `format()` / f-string 的各 spec 类型(§9.3)。
- `std.option` / `std.result` 还为各自类型提供固有方法:`is_some` /
  `is_none` / `unwrap` / `unwrap_or`(Option),`is_ok` / `is_err` /
  `unwrap`(Result)。

### 9.3 Prelude 清单(std 隐式导入)

v5 的 prelude 不再是「只注入 `std.prelude` 一个模块」,而是一份**清单**:
驱动(`rsl-core`)在加载入口文件后,把 `STDLIB_MODULES` 列出的全部六个
std cdylib —— `std.prelude` / `std.option` / `std.result` / `std.ops` /
`std.iter` / `std.fmt` —— 一并加载,并把它们的全部 `pub` 项折叠进每个
用户模块的作用域。

机制要点:
- 加载器(`module_loader.rs`)解析 `libstd_<name>.{so,dylib,dll}`,把六个
  std 模块的 `ModuleId` 收进 `ModuleGraph.stdlib_modules`。
- 类型检查侧:`driver.rs::gather_stdlib_items` 把每个 std 模块的 AST 条目
  并入当前模块的 `collect()` 作用域 —— 这正是替代旧「语言核心内置合成」
  的机制;`build_import_info` 把 std 模块的 `pub` 名加进 `from_names`。
- 运行时侧:`build_slots` 把 std 模块的 `pub` 项、struct / enum 构造器
  目录折叠进每个用户模块的 slot。
- **std 模块自身被排除**在隐式注入之外 —— 否则每个 std 模块会依赖其它
  所有 std 模块,产生 `option → ops → option` 初始化环。std 模块之间的
  交叉引用改由 `gather_stdlib_items`(类型检查期)和各 cdylib `RootModule`
  的 `imports` 字段解决。
- 仅作用于 Project / Entry 来源的 `.rsl` 文件;dylib 模块不被注入。
- 通过 `RunOptions::no_prelude = true` 关闭(用于 hermetic 测试)。
- 任一 `libstd_*` 在搜索路径上缺失则跳过该模块(部分 std 安装仍可用)。

默认隐式导入集 = 六个 std cdylib 的全部 `pub` 项,按模块列出:

| 模块 | 默认引入的项 |
|---|---|
| `std.prelude` | `abs` / `min` / `max` / `clamp` / `pow_i64` / `sqrt` / `powf` / `floor` / `ceil` / `round` / `int_to_float` / `float_to_int` / `xor` |
| `std.option` | 类型 `Option` 及变体 `Some` / `None`;固有方法 `is_some` / `is_none` / `unwrap` / `unwrap_or`;`Try` / `FromResidual` impl |
| `std.result` | 类型 `Result` 及变体 `Ok` / `Err`;固有方法 `is_ok` / `is_err` / `unwrap`;`Try` / `FromResidual` impl |
| `std.ops` | 六个 Range 类型;`ControlFlow`;trait `Try` / `FromResidual` / `Add` / `Sub` / `Mul` / `Div` / `Rem` |
| `std.iter` | trait `Iterator` / `IntoIterator` / `DoubleEndedIterator`;`Range` / `RangeInclusive` / `RangeFrom` 的 `Iterator` impl |
| `std.fmt` | 九个格式 trait `Display` / `Debug` / `LowerHex` / `UpperHex` / `Binary` / `Octal` / `Pointer` / `LowerExp` / `UpperExp`;`Formatter`;`Align` / `Sign` |

`std.prelude` 的标量数值函数签名:

| 名字 | 签名 | 说明 |
|---|---|---|
| `abs` | `fn(Int) -> Int` | 绝对值 |
| `min` / `max` | `fn(Int, Int) -> Int` | 二元极值 |
| `clamp` | `fn(Int, Int, Int) -> Int` | 上下界裁剪 |
| `pow_i64` | `fn(Int, Int) -> Int` | 负指数返回 0 |
| `sqrt` / `floor` / `ceil` / `round` | `fn(Float) -> Float` | 浮点初等函数 |
| `powf` | `fn(Float, Float) -> Float` | 浮点幂 |
| `int_to_float` / `float_to_int` | `fn(Int) -> Float` / `fn(Float) -> Int` | 数值转换 |
| `xor` | `fn(Bool, Bool) -> Bool` | 布尔异或 |

#### format 子系统

内置 `format(template, ...args) -> str` 是一个变参函数:解析模板字符串,
把每个 `{…}` 占位符用对应参数渲染。f-string 与之共用同一引擎(§5.9)。

完整 Rust 风格 format spec 语法(占位符 `{ arg : spec }` 中 `:` 之后部分):

```
[[fill]align][sign]['#']['0'][width]['.'precision][type]
```

| 字段 | 取值 | 含义 |
|---|---|---|
| `fill` | 任意字符 | 填充字符(须紧跟一个 align 字符) |
| `align` | `<` / `>` / `^` | 左对齐 / 右对齐 / 居中 |
| `sign` | `+` | 正数也显示符号 |
| `#` | — | alternate:进制前缀 `0x` / `0o` / `0b` |
| `0` | — | 零填充(在符号 / 进制前缀之后补 `0`) |
| `width` | 整数 | 最小字段宽度 |
| `.precision` | `.整数` | 浮点精度 / 字符串截断长度 |
| `type` | 见下表 | 选择渲染用的格式 trait |

占位符 `arg` 部分支持 `{}`(下一个位置参数)、`{0}` / `{1}`(显式下标)、
`{name}`(命名占位符)。`{{` / `}}` 表示字面大括号。

`type` 字符到九个 `std.fmt` 格式 trait 的映射:

| `type` | 格式 trait | 用户类型实现的方法名 |
|---|---|---|
| 空 | `Display` | `to_string` |
| `?` | `Debug` | `debug` |
| `x` | `LowerHex` | `lower_hex` |
| `X` | `UpperHex` | `upper_hex` |
| `b` | `Binary` | `binary` |
| `o` | `Octal` | `octal` |
| `e` | `LowerExp` | `lower_exp` |
| `E` | `UpperExp` | `upper_exp` |
| `p` | `Pointer` | `pointer` |

标量类型(`Int` / `Float` / `str` / …)的渲染由格式引擎内建。`#` / `+` /
`0` / width / precision / alignment 作为参数随 `Formatter` 传给格式 trait
的 `fmt` 方法。spec 解析错误产生运行时错误。

### 9.4 运算符 trait 命名约定

用户类型重载二元运算时,实现以下方法名:

| 运算 | 方法 |
|---|---|
| `a + b` | `fn add(self, rhs: Rhs) -> Out` |
| `a - b` | `fn sub` |
| `a * b` | `fn mul` |
| `a / b` | `fn div` |
| `a % b` | `fn rem` |
| `a == b` | `fn eq` |
| `a != b` | `fn ne` |
| `a < b` `<=` `>` `>=` | `fn lt` / `le` / `gt` / `ge` |

签名约束目前比较宽松 —— 类型检查器只确认 `OP` 操作数能在该类型上找到对应方法。

### 9.5 未来位 (M-stage 之后)

- `Vec` / `HashMap` / `String` 等容器类型(M3+);
- `print` / `eprint` / `dbg` 改为基于 `Display` trait 约束(替代当前
  临时的「Display 友好打印」)。

(`Iterator` 标准库 trait、`Display` / `Debug` 等格式 trait、`std.iter` /
`std.fmt` 已在 v5 落地,见 §13。)

---

## 10. 错误码表 (按子系统分类)

### 10.1 词法 / 语法 (rsl-syntax)
- `E0001`–`E0024`:词法层(未终止字符串 / f-string / char、非法转义、char 字面量长度错等)。
- `E0030`–`E0050`:解析层(意外 token、期待类型等)。
- `E0060`:f-string 内非法 token。
- `E0070`–`E0072`:解析期 token 失配(期待某 token / 字段名 / `;`)。
- `E0080`–`E0083`:`pub` 位置错、import 路径 / import 列表结构错。
- `E0200`、`E0207`、`E0230`、`E0240`:模块路径、`-` 模式、泛型参数声明、`impl` 上误用 `pub`。

### 10.2 类型推断 (rsl-types)
- `E0004`:`match` 不完备 / 零分支 / 不可达分支。
- `E0061`:实参数量错误。
- `E0100`/`E0107`:类型名未解析 / 泛型参数数量错。
- `E0119`:同 `(Trait, ADT)` 重复 `impl`。
- `E0120`:一元 `-` 用在非数值上。
- `E0130`:运算符未对该类型定义。
- `E0141`/`E0142`:未定义函数 / 参数数量错。
- `E0143`/`E0144`/`E0145`:元组结构体 / 单元结构体 / 元组变体的构造错。
- `E0146`/`E0147`:单元变体误用括号 / 记录变体须用记录字面量语法。
- `E0150`:未定义名字。
- `E0160`:返回类型与签名不一致。
- `E0170`–`E0174`:结构体字面量 / 字段访问相关错。
- `E0210`–`E0219`:模式匹配错(类型失配、未知构造器、字段数错、or-pattern 绑定不一致等)。
- `E0220`:无法规约关联类型投影。
- `E0268`:`break` / `continue` 在 loop 之外。
- `E0277`:trait bound 不满足 (含继承)。
- `E0369`:二元运算未实现。
- `E0405`/`E0411`:trait / Self 未定义。
- `E0599`:类型上不存在该方法。
- `E0614`:类型不可解引用。
- `E0623`:`where 'a: 'b` 不被满足。
- `E0720`:`?` 用在非 Option / Result 上。

### 10.3 借用检查 (rsl-borrow)
- `E0382`:已 move,后续使用。
- `E0502`:同一 place 上 Shared 与 Mut 并存。
- `E0505`/`E0506`:被借用期间值被 move / 被赋值。
- `E0594`:对不可变绑定 / 不可变路径 / `&T` 解引用进行赋值。
- `E0596`:在不可变接收者上调用 `&mut self` 方法。
- `E0597`:返回函数局部变量的引用 / 借用未活够长。

---

## 11. 常用语法示例集成

### 11.1 Hello world + main

```rsl
print("loaded");          // 加载时执行

fn main() {
    print("from main");
}
```

### 11.2 结构体 + 方法 + trait + 运算符

```rsl
struct V2 { x: Int, y: Int }

impl V2 {
    fn new(x: Int, y: Int) -> V2 { V2 { x, y } }
    fn add(self, rhs: V2) -> V2 { V2 { x: self.x + rhs.x, y: self.y + rhs.y } }
}

let a = V2.new(1, 2);
let b = V2.new(3, 4);
let c = a + b;            // 走 V2.add (运算符重载)
print(c.x);               // 4
print(c.y);               // 6
```

### 11.3 枚举 + match + Option

```rsl
fn first_positive(xs: Option<Int>) -> Int {
    match xs {
        Option.Some(n) if n > 0 => n,
        Option.Some(_) | Option.None => 0,
    }
}

print(first_positive(Option.Some(5)));   // 5
print(first_positive(Option.None));      // 0
```

### 11.4 泛型 + 关联类型 + GAT

```rsl
trait Iterator {
    type Item;
    fn next(&mut self) -> Option<Self.Item>;
}

struct Counter { val: Int, limit: Int }

impl Iterator for Counter {
    type Item = Int;
    fn next(&mut self) -> Option<Int> {
        if self.val < self.limit {
            let cur = self.val;
            self.val = self.val + 1;
            Option.Some(cur)
        } else {
            Option.None
        }
    }
}

let mut c = Counter { val: 0, limit: 3 };
loop {
    match c.next() {
        Option.Some(v) => print(v),
        Option.None => break,
    }
}
```

### 11.5 显式生命周期 + outlives

```rsl
fn longer<'a, 'b: 'a>(x: &'a Int, _y: &'b Int) -> &'a Int { x }

let a: Int = 1;
let b: Int = 2;
print(longer(&a, &b));
```

### 11.6 闭包 + 捕获

```rsl
let mut count = 0;
let mut tick = |n| { count = count + n; };
tick(1);
tick(2);
print(count);           // 3

let val = 10;
let snapshot = move |x| val + x;   // move 把 val 按值拷贝进闭包
print(snapshot(5));     // 15
```

### 11.7 import + 跨模块调用

```rsl
// math.rsl
pub fn square(x: Int) -> Int { x * x }

// main.rsl
from .math import { square };
print(square(7));   // 49
```

```rsl
// 别名形式
import .math as m;
print(m.square(7));
```

---

## 12. 动态库 ABI 子系统 (rsl_abi)

`rsl_abi` 是一个 Rust crate,定义了所有跨 dylib 边界的 FFI-stable 类型 + 描述符,
以及单个 `RootModule` 入口表。Rust 写成 cdylib 后,rslc 通过 `dlopen` 加载、
读 `RootModule`、验证 ABI 版本和目标三元组,然后把 dylib 的 `pub` 项注入到 rsl
源文件的作用域。

### 12.1 ABI 版本和魔数

```
RSL_ABI_VERSION = 3
RSL_ROOT_MAGIC  = b"RSLMOD\0\x03"
ROOT_MODULE_SYMBOL = "rsl_root_module_v1"     // v2 / v3 不变
```

- 任何 layout-incompatible 改动(新增字段、改变 vtable 大小、重新排序)都 bump
  `RSL_ABI_VERSION`。v3 引入 `SValue` 动态值 wire 形式、`STypeRef`、
  `TraitDesc` / `MethodDesc` / `ImplDesc`、`RootModule.traits` / `.impls` /
  `.imports`、以及 `TypeDesc.generics`,故升到 3。
- 加载器同时接受 v2 与 v3 的 dylib;`abi_version` 落在两者之外则
  报 ABI 不匹配。
- 魔数末字节单独追踪 `RootModule` 结构形状版本(独立于 `abi_version`),
  v3 因新增 `traits` / `impls` 切片而置为 `\x03`。
- `target_triple` 必须与 rslc 的编译目标精确相等(`rslc` 单平台分发,std 与 rslc
  一同打包,因此 std 也只针对该平台编译)。
- `.rsi` 文本通过 blake3 哈希自校验;dylib 旁可放同名 `.rsi` sidecar,
  loader 自动校验匹配并在缺失时(可选)落地一份。

### 12.2 ABI 稳定类型 (`S*`)

`rsl_abi` 导出一族 `#[repr(C)]` 镜像 Rust 等价类型的 wire 表示:

| 类型 | 对应 Rust | 备注 |
|---|---|---|
| `SUnit` | `()` | ZST |
| `SStr<'a>` / `SString` | `&str` / `String` | 指针 + 长度(+ 容量 + alloc vtable) |
| `SSlice<'a, T>` / `SSliceMut<'a, T>` | `&[T]` / `&mut [T]` | |
| `SVec<T>` | `Vec<T>` | 携带 alloc vtable,跨 alloc drop 正确 |
| `SBox<T>` | `Box<T>` | |
| `SOption<T>` / `SResult<T,E>` | `Option<T>` / `Result<T,E>` | `#[repr(C, u8)]` |
| `STuple2..STuple12` | 元组 | repr(C) 多元组 |
| `SAllocLayout` / `SAllocVTable` | `core::alloc::Layout` / GlobalAlloc | FFI-stable allocator handle |

所有 owning 类型(`SString`、`SVec`、`SBox`)都带一个 `&'static SAllocVTable`
指针,`Drop` 走对应 allocator,保证跨 dylib drop 正确。

#### SValue —— v3 动态值 wire 形式

rsl 是 tree-walk 解释执行、不做 monomorphization,泛型 ADT 实例跨 FFI
边界无法是一个固定的 `#[repr(C)]` 结构体。v3 因此引入 `SValue`:一个
`#[repr(C, u8)]`、FFI 稳定的*标签化动态值*。

```rust
#[repr(C, u8)]
pub enum SValue {
    Unit,
    Int(i64),
    Float(f64),
    Bool(bool),
    Char(u32),          // Unicode 码点
    Str(SString),
    List(SVec<SValue>), // 元组 / vec-like
    Adt(SBox<SAdt>),    // struct 或 enum 变体,装箱以保持枚举体积有限
}

#[repr(C)]
pub struct SAdt {
    pub type_name: SString,         // 如 "Option" / "Range"
    pub variant: SString,           // enum 变体名;struct 为空
    pub shape: SAdtShape,           // Record/Tuple/Unit/EnumUnit/EnumTuple/EnumStruct
    pub fields: SVec<SAdtField>,    // SAdtField { name: SString, value: SValue }
}
```

rsl 运行时(`rsl-jit`)在 FFI shim 处把原生 `Value` 与 `SValue` 互相
marshal;dylib 的 Rust 代码直接收发 `SValue`。标量内联,owning 形式
(`Str` / `List` / `Adt`)经携带 alloc vtable 的 owned 类型传递,保证
跨 allocator 的 `Drop` 正确。

### 12.3 描述符与全局表

加载器读到的 `RootModule` 把 dylib 的 API 拆成若干并列 slice。v3 在
v2 的三个 slice 之上新增 `traits` / `impls` / `imports`:

```rust
#[repr(C)]
pub struct RootModule {
    pub magic: [u8; 8],
    pub abi_version: u32,
    pub rslc_version: SStr,
    pub target_triple: SStr,
    pub crate_name: SStr,
    pub crate_version: SStr,
    pub rsi_blob: SStr,
    pub rsi_hash: [u8; 32],
    pub types: SSlice<&TypeDesc>,            // 每个 #[derive(RSLExtern)] 的类型
    pub fns: SSlice<&FnDesc>,                // 每个 #[rsl_extern] 的函数
    pub trait_impls: SSlice<&TypeImplBinding>,  // v2 核心五 trait vtable
    pub traits: SSlice<&TraitDesc>,          // v3:本 dylib 导出的 trait 契约
    pub impls: SSlice<&ImplDesc>,            // v3:泛型 trait / 固有 impl
    pub imports: SSlice<SStr>,               // v3:本 dylib 合成模块所 import 的模块路径
}
```

- `TypeDesc` 记录类型名、layout、shape (Record/Tuple/Unit/Enum/Alias)、
  `drop_fn`,v3 新增 `generics`(泛型参数名,按声明序;泛型类型的
  layout 报 0,其实例跨 FFI 用 `SValue`)。
- `FnDesc` 记录 rsl 可见名、导出符号名(`__rsl_fn__<name>`)、形参 /
  返回类型;v3 起形参 / 返回类型字段用 `STypeRef`。
- `STypeRef` 是 v3 的 FFI 稳定类型引用,`#[repr(C, u8)]`,可递归:
  `Scalar(u8)` / `AdtRef(name, args)` / `Param(name)` / `SelfTy` /
  `Projection(&base, name)` / `Ref(mutable, &inner)`。
- `TraitDesc` 记录 trait 名、trait 级泛型参数、关联类型名、方法
  (`&MethodDesc` 切片)、super trait 名。
- `MethodDesc` 记录 rsl 方法名、导出符号(trait 默认体未 lower 成
  shim 时为空)、`self_kind`(NONE/VALUE/SHARED/MUT)、形参类型
  (`STypeRef`,不含接收者)、返回类型、是否有默认体。
- `ImplDesc` 记录 `trait_name`(空 ⇒ 固有 impl)、`self_ty`
  (`STypeRef`)、impl 级泛型、关联类型绑定(`SAssocBinding`)、方法。
- `TypeImplBinding = (type_name, TraitImplDesc { trait_id, vtable })`
  仍是 v2 核心五 trait 的桥接通道:`SDROP_ID` / `SCLONE_ID` /
  `SPARTIALEQ_ID` / `SDEBUG_ID` / `SDEFAULT_ID`。库 trait
  (`Try` / `Iterator` / `Display` / …)改走 v3 的 `impls` 通道。

加载器从 `types` / `traits` / `impls` 合成等价的 `struct` / `enum` /
`trait` / `impl` AST 条目并注入到 import 它的模块(`rsl-dylib::rsi`)。

### 12.4 在 Rust 端导出 dylib

```rust
// Cargo.toml: [lib] crate-type = ["cdylib"]
use rsl_abi::SValue;
use rsl_abi_derive::{rsl_extern, rsl_impl, rsl_trait, RSLExtern};

// v3:#[derive(RSLExtern)] 支持泛型类型。
#[derive(RSLExtern)]
#[repr(C, u8)]
pub enum MyOption<T> { None, Some(T) }

// v3:所有 #[rsl_extern] 自由函数统一 `extern "C" fn(SVec<SValue>) -> SValue`。
#[rsl_extern]
pub fn helper(x: SValue) -> SValue { /* ... */ }

// 核心五 trait 仍可通过 #[rsl_extern] impl 桥接(走 v2 vtable 通道):
#[rsl_extern] impl Clone for Point { /* ... */ }

// 库 trait 用 #[rsl_trait] 注册成 v3 `TraitDesc`:
#[rsl_trait]
trait Try {
    type Output;
    type Residual;
    fn branch(self) -> ControlFlow<Self::Residual, Self::Output>;
}

// 泛型 impl 用 #[rsl_impl]:宏把每个方法体提升为 extern "C" wrapper,
// 整块合成一个 `ImplDesc`。方法体在 SValue-land 求值,接收者绑定为
// 名为 `self` 的 SValue;签名里的 rsl 类型仅作描述符元数据。
#[rsl_impl]
impl<T> Try for MyOption<T> {
    type Output = T;
    type Residual = MyOption<Never>;
    fn branch(self) -> ControlFlow<MyOption<Never>, T> {
        /* … 用 SValue 构造 ControlFlow … */
    }
}

// 每个 cdylib 在 crate 根部调用一次,生成 rsl_root_module_v1 入口;
// v3 的 `imports` arm 声明本 dylib 合成模块所依赖的模块路径:
rsl_abi::declare_root!(
    crate_name = "plugin",
    crate_version = "0.1.0",
    imports = ["std.ops"],
);
```

宏与注册通道:
- **`#[derive(RSLExtern)]`**(proc-macro derive):为 `struct` / `enum`
  生成 `TypeDesc` 静态,经 `linkme::distributed_slice` 注册到
  `RSL_TYPES`,并贡献一段 `.rsi` 文本片段到 `RSL_RSI_FRAGMENTS`。
  v3 支持泛型类型 —— 泛型参数名进入 `TypeDesc.generics`,layout 报 0。
- **`#[rsl_extern]`**(proc-macro attribute):
  - 应用于 `fn` ⇒ 重写为 `#[no_mangle] extern "C"` +
    `#[export_name = "__rsl_fn__<name>"]`,生成 `FnDesc` 注册到
    `RSL_FNS`。v3 起每个导出符号统一为
    `extern "C" fn(SVec<SValue>) -> SValue`。
  - 应用于 `impl <CoreTrait> for <Type>`(`CoreTrait` 仍须是核心五
    Clone / PartialEq / Debug / Default / Drop 之一)⇒ 构造静态 vtable,
    生成 `TypeImplBinding` 注册到 `RSL_TRAIT_IMPLS`。
- **`#[rsl_trait]`**(proc-macro attribute):应用于 `trait` 定义 ⇒
  读取其名字、trait 级泛型、关联类型、方法签名、super-trait,生成
  `TraitDesc` + 各 `MethodDesc` 静态并注册到 `RSL_TRAITS`。被标注的
  Rust `trait` 不会原样保留 —— 库 trait 的方法签名可命名 rsl-only
  类型(`Int` / `Option` / …),它们是纯契约、不作为 Rust trait 类型
  检查。`std.ops` / `std.iter` / `std.fmt` 的全部库 trait(`Try` /
  `FromResidual` / `Iterator` / `Display` / 九个格式 trait / 运算符
  trait …)都用它声明。
- **`#[rsl_impl]`**(proc-macro attribute):应用于一个语法上完整的
  `impl` 块 ⇒ 每个方法提升为一个 `extern "C"` marshalling wrapper,
  导出符号 `__rsl_method__<Type>__<Trait>__<method>`;整块合成一个
  `ImplDesc` 注册到 `RSL_IMPLS`。方法体在 `SValue`-land 求值:接收者
  (`self` / `&self` / `&mut self`)和每个形参都绑定为 `SValue`,体须
  产出 `SValue`;签名里的 rsl 级类型只作描述符元数据,不与体做 Rust
  类型检查。`std.option` / `std.result` / `std.iter` 的全部 impl 用它。
- **`register_trait!(&TraitDesc)`** / **`register_impl!(&ImplDesc)`**
  (声明宏):把手写的 `TraitDesc` / `ImplDesc` 静态注册进 v3 的
  `RSL_TRAITS` / `RSL_IMPLS` 通道 —— `#[rsl_trait]` / `#[rsl_impl]`
  分别是这两个声明宏的 proc-macro 封装,仍想手写描述符时可直接用
  声明宏。
- **`declare_root!`** 的 `imports = [...]` arm:把本 dylib 合成模块所
  依赖的模块路径写进 `RootModule.imports`。

### 12.5 在 rsl 源文件中导入

rsl 端语法不变 —— `import` 命令既可以引用 `.rsl` 源文件,也可以引用同目录或 stdlib
路径下的 cdylib。解析顺序:

1. `<base>/<last>.rsl`
2. `<base>/<last>/lib.rsl`
3. `<base>/lib<last>.{so,dylib,dll}`
4. `<base>/<last>.{so,dylib,dll}`

对应 cdylib 命中后,rslc 调 `rsl_root_module_v1`、验证 magic + abi_version +
target_triple + blake3(rsi_blob),然后从 `RootModule` 描述符直接合成一份等价的
`ast::Module`(panic-stub 体 + `return DEFAULT_LITERAL` 让类型检查通过 —— FFI shim
会在 `call_fn` 入口拦截,真正去 invoke 导出的 `extern "C"` 符号)。

`package.toml` 通过 `[dylib]` 段携带按平台分别的 cdylib 路径:

```toml
[package]
name = "foo"
version = "0.3.2"

[dylib]
"x86_64-apple-darwin"      = "platform/macos-x64/libfoo.dylib"
"aarch64-apple-darwin"     = "platform/macos-arm/libfoo.dylib"
"x86_64-unknown-linux-gnu" = "platform/linux-x64/libfoo.so"
```

注:在「随 rslc 一起分发」的场景下不需要 `[dylib]` —— 直接编译为 rslc 编译时的同
平台 cdylib 即可。

### 12.6 v3 FFI shim —— 统一 SValue marshalling

v2 的 `DylibFnSig` 单形态签名枚举(只支持 `Int` / `Float` / `Bool` 的
固定几种 arity)在 v3 已**废弃**。v3 的 FFI shim 不再做签名分类:

- 每个 `#[rsl_extern]` 导出符号统一为
  `extern "C" fn(SVec<SValue>) -> SValue`。
- shim(`crates/rsl-jit/src/treewalk/ffi.rs`)在调用点把 rsl 原生
  `Value` marshal 成 `SValue`、调用、再把返回的 `SValue` unmarshal
  回 `Value`。`build_slots` 只需解析原始符号指针,无需匹配签名。
- 因此 `str` / `Vec` / 列表 / 用户 ADT / 泛型 ADT **全部能跨 FFI
  边界** —— 这正是 v2 受限于 `DylibFnSig` 标量枚举所做不到的。
- `&mut self` 方法的约定:由于 `SValue` 按值传递,dylib 端的
  `&mut self` 方法返回一个二元 `SValue::List([new_self, result])`,
  shim 把元素 0 写回接收者引用、把元素 1 作为方法结果。

---

## 13. 标准库 (`std/`)

随 rslc 一起编译、单平台分发。每个 `std/<x>` 子目录是一个 Rust cdylib;
打包 `std/<x>/<crate>.{ext}` 与 rslc 二进制并存,运行时通过 `RSL_STDLIB_DIR`
解析路径:

1. `$RSL_STDLIB_DIR` 环境变量(覆盖)。
2. `<rslc_exe>/../lib`(生产 install layout)。
3. 编译期 baked-in `RSL_STDLIB_DIR`(由 rsl-core build.rs 设定为 workspace 的
   `target/<profile>`,方便 dev 直接跑)。

`import std.X` 翻译为查找 `libstd_X.{so,dylib,dll}`。

v5 的 `std/` 下有**六个** cdylib crate。它们由驱动经 prelude 清单
(§9.3)自动加载,其 `pub` 项在每个用户模块直接可见。这些 cdylib 用
phantom Rust 类型 + `#[derive(RSLExtern)]` 喂出 `TypeDesc` 形状,用
`#[rsl_trait]` 声明 trait 契约、`#[rsl_impl]` 声明 impl;运行时实例
始终是 `SValue::Adt`,从不是这些 Rust 类型。

### 13.1 六个 std cdylib

| crate | 内容 |
|---|---|
| `std.prelude` | 标量数值 / 布尔函数:`abs` / `min` / `max` / `clamp` / `pow_i64` / `sqrt` / `powf` / `floor` / `ceil` / `round` / `int_to_float` / `float_to_int` / `xor`。 |
| `std.option` | `enum Option<T> { None, Some(T) }`;固有方法 `is_some` / `is_none` / `unwrap` / `unwrap_or`;`impl Try for Option<T>`(残值类型 `Option<Never>`)与 `impl FromResidual for Option<T>`。 |
| `std.result` | `enum Result<T, E> { Ok(T), Err(E) }`;固有方法 `is_ok` / `is_err` / `unwrap`;`impl Try`(残值 `Result<Never, E>`)与 `impl FromResidual`。 |
| `std.ops` | 六个 Range 类型 `Range` / `RangeInclusive` / `RangeFrom` / `RangeTo` / `RangeToInclusive` / `RangeFull`;`enum ControlFlow<B, C> { Continue(C), Break(B) }`;trait `Try` / `FromResidual` 与运算符 trait `Add` / `Sub` / `Mul` / `Div` / `Rem`。 |
| `std.iter` | trait `Iterator { type Item; fn next(&mut self) -> Option<Item> }` / `IntoIterator` / `DoubleEndedIterator`;为 `Range` / `RangeInclusive` / `RangeFrom` 提供 `Iterator` impl(`RangeTo` / `RangeToInclusive` / `RangeFull` **无** `Iterator` impl)。 |
| `std.fmt` | 九个格式 trait `Display` / `Debug` / `LowerHex` / `UpperHex` / `Binary` / `Octal` / `Pointer` / `LowerExp` / `UpperExp`;`Formatter`;`enum Align` / `enum Sign`。 |

`std.option` / `std.result` / `std.iter` 各自的 `declare_root!` 用
`imports` arm 声明对 `std.ops`(及 `std.option`)的依赖。

### 13.2 待发布(backlog)

- `std.io`:文件 / stdin 读写,封装 `Vec<u8>` / `String`。
- `std.collections`:`Vec` / `HashMap` / `HashSet` 的 rsl-friendly wrapper。
- `std.iter` 的标准组合子(`map` / `filter` / `collect`)。

---

## 14. 兼容性提示 (与 Rust 的关键差异)

### 14.1 已对齐 (v3 + v4 + v5)

v3 已落地:

- `*expr` 解引用 (§5.4, §5.6 的 P4)
- `+=` / `-=` / `*=` / `/=` / `%=` / `&=` / `|=` / `^=` / `<<=` / `>>=` 复合赋值 (§5.5)
- `if let` 与 `while let` (§5.7)
- `type Foo = Bar;` 自由别名,含泛型 (§3.X 的 P6)
- 位运算 `&` / `|` / `^` / `<<` / `>>` 作为表达式与运算符重载

v4 已落地:

- **F6** `0x` / `0o` / `0b` 进制字面量 + `_` 数字分隔符 (§1.2)
- **F5** 函数默认参数 `fn f(x: Int = 0)` + 调用点命名实参 `f(name = value)` (§3.1, §5.x);
  方法调用目前仅支持位置实参 / 无默认值(运行时拒绝命名实参)
- **F2** 独立 range 表达式 `a..b` / `a..=b`(v5 扩展为六形态,见下)
- **F1** 迭代器驱动的 `for x in EXPR`:统一 desugar 为
  `match __it.next() { Some(x) => ..., _ => break }`,经 method-resolve
  分派 `next()`(任何带 `fn next(&mut self) -> Option<T>` 的类型都能驱动)
  (§5.7.1;v5 取消了 range 计数器快路径)
- **F3** 通用 `?`:基于 `Try` / `FromResidual`,用户类型实现 `branch`
  即可被 `?` 接管;类型检查器把外层 fn 返回类型线程化进 `?` 推断,
  校验 `FromResidual`(§5.7.2;v5 取消了 Option/Result 快路径)
- **F4** 格式说明符:`{x}` Display、`{x:?}` Debug、整数进制、浮点精度等

v5 已落地(rsl_abi v3 + std 库重构):

1. **语言核心拆除内置合成** —— `rsl-types` 不再向每个模块合成
   `Option` / `Result` / `Range` / `ControlFlow` ADT 和 `Try` /
   `Iterator` / `Display` 等 trait;这些类型 / trait 全部改由 std cdylib 提供。
2. **六个 std cdylib** —— `std/` 下 `prelude` / `option` / `result` /
   `ops` / `iter` / `fmt` 六个 Rust Extension (§13)。
3. **prelude 清单** —— 驱动加载六个 std cdylib,把全部 `pub` 项折叠进
   每个用户模块作用域(§9.3)。
4. **`?` 纯 `Try`** —— `Try` / `FromResidual` 来自 `std.ops`;**所有**
   类型(Option / Result 在内)统一走 `branch` → `ControlFlow` →
   `from_residual`,无任何硬编码快路径 (§5.7.2)。
5. **`for` 统一迭代** —— 所有 for 头部统一 desugar 走 `next()`;range
   字面量无计数器快路径,`Range` 等由 `std.iter` 的 `Iterator` impl
   驱动 (§5.7.1)。
6. **六形态 Range** —— `a..b` / `a..=b` / `a..` / `..b` / `..=b` / `..`,
   全部为 `std.ops` ADT;`RangeTo` / `RangeToInclusive` / `RangeFull`
   不可迭代 (§5.10)。
7. **f-string 降级为 `format()`** —— parser 在解析期把 f-string 直接
   降级成 `format(...)` 调用,无独立 AST 节点 (§5.9)。
8. **`format()` + 完整 format spec** —— `[[fill]align][sign]['#']['0'][width]['.'precision][type]`
   全语法 + 九个 `std.fmt` 格式 trait (§9.3)。
9. **`panic` 求值类型为 `!`** —— 发散,与任意期待类型兼容 (§9.1)。
10. **rsl_abi v3** —— magic `RSLMOD\0\x03`、`RSL_ABI_VERSION = 3`,
    加载器兼容 v2 / v3 (§12.1)。
11. **`SValue` 动态值 wire 形式** —— `#[repr(C,u8)]` FFI 稳定动态值,
    含 `SAdt` / `SAdtField` (§12.2)。
12. **v3 描述符** —— `STypeRef` / `TraitDesc` / `MethodDesc` / `ImplDesc` /
    `SAssocBinding`;`RootModule` 新增 `traits` / `impls` / `imports`;
    `TypeDesc.generics` (§12.3)。
13. **统一 SValue marshalling** —— 所有 `#[rsl_extern]` 导出符号统一
    `extern "C" fn(SVec<SValue>) -> SValue`;v2 `DylibFnSig` 标量枚举
    限制取消,`str` / `Vec` / 用户 ADT / 泛型 ADT 均可跨边界 (§12.6);
    derive 宏支持泛型 `RSLExtern`,新增 `#[rsl_trait]`(trait 契约注册)
    与 `#[rsl_impl]`(impl 注册 + 自动生成 `extern "C"` wrapper)两个
    proc-macro、`register_trait!` / `register_impl!` 声明宏与
    `declare_root!` 的 `@imports` arm (§12.4)。

### 14.2 仍未对齐 (持续差异)

- 所有命名空间访问用 `.` —— 没有 `::` 与 turbofish。`Type.method` 与 `Type::method` 在 RSL 中后者是语法错误。
- `Int` / `Float` 是默认数值类型别名,`Int` ≡ `i64`、`Float` ≡ `f64`。要精确控制宽度直接写 `i32` / `u8` / `f32` 等。
- 字符串字面量类型是 `str`,无 `&str` / `String` 区分。
- 没有显式 `dyn Trait` / trait 对象,trait 仅静态分派。
- 没有 lifetimes 与 type 参数的「在签名前面 + bounds 后置」混搭 —— `where` 只支持生命周期,trait bounds 在参数声明位上书写:`<T: Show + Greet>`。
- 没有 `unsafe` / `extern`。FFI 通过 `import` 一个 cdylib 模块完成(详见 §12)。
- 没有 macros、没有 `mod {}` 块声明 —— 一个文件就是一个模块。
- 命名实参仅自由 `fn` 支持;方法调用 / 闭包 / dylib FFI / 内置 `print` 等保持位置实参。
- 跨类型残值经 per-type `FromResidual` impl 实现:每个 std 类型
  (`Option` / `Result`)各自携带 `FromResidual` impl;`Option` → `Result`
  这类跨类型残值需用户在外层返回类型上提供对应的 `FromResidual` impl
  (§5.7.2)。
