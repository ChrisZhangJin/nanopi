//! Agent names: who the user sees working, in place of `a1`, `a2`.
//!
//! Models are not random: asked for "a historical figure whose work suits
//! the task", they pick the same famous name for similar work every
//! time. So each run of nanopi draws a fresh [`shortlist`] from
//! [`FIGURES`] at random, the dispatching model is shown it and picks the
//! name that suits each task from it, and an agent dispatched without a
//! usable name gets a random unused one. The id stays the agent's
//! identity everywhere (tools, reports, `/agents show a2`); the name is
//! for people, and `/agents show <name>` finds it too.

use std::sync::OnceLock;

// Keep the draw pool and its display biographies in one source of truth.
macro_rules! figures {
    ($($name:literal => $bio:literal),+ $(,)?) => {
        /// The historical names drawn for each run's shortlist.
        pub const FIGURES: &[&str] = &[$($name),+];
        const BIOGRAPHIES: &[(&str, &str)] = &[$(($name, $bio)),+];
    };
}

figures! {
    // Computing and information
    "Turing" => "艾伦·图灵提出图灵机模型，为可计算性理论奠基；二战中参与破译德国恩尼格玛密码。",
    "Lovelace" => "阿达·洛夫莱斯为巴贝奇的分析机撰写注释，其中给出了计算伯努利数的程序步骤。",
    "Babbage" => "查尔斯·巴贝奇设计差分机和分析机；后者已包含存储、运算和程序控制的构想。",
    "Hopper" => "格蕾丝·霍珀开发早期编译系统 A-0，推动面向商业应用的 COBOL 语言发展。",
    "Shannon" => "克劳德·香农创立信息论，用熵度量信息；也阐明了布尔代数在开关电路中的应用。",
    "Dijkstra" => "艾兹赫尔·迪杰斯特拉提出最短路径算法，推动结构化程序设计，并用信号量处理并发同步。",
    "Zuse" => "康拉德·楚泽于 1941 年建成 Z3，一台可编程的二进制机电计算机，并设计了早期编程语言。",
    "Hamming" => "理查德·汉明发明汉明码，使数字通信能检测错误并纠正单比特错误。",
    "von Neumann" => "约翰·冯·诺伊曼参与阐述存储程序计算机架构，并与摩根斯特恩合著博弈论经典著作。",
    "Church" => "阿隆佐·丘奇创立 λ 演算，用以研究函数与计算，并证明了判定问题不可解。",
    "Backus" => "约翰·巴科斯领导开发 Fortran，并推动了用形式化规则描述编程语言语法的方法。",
    "McCarthy" => "约翰·麦卡锡提出“人工智能”这一名称，并设计了 Lisp 语言，推动符号计算研究。",
    "Ritchie" => "丹尼斯·里奇设计了 C 语言，并与肯·汤普森等人共同开发 Unix，影响了后来的操作系统和编程工具。",
    "Engelbart" => "道格拉斯·恩格尔巴特发明鼠标，1968 年公开演示了超文本、交互编辑与远程协作。",
    "Licklider" => "约瑟夫·利克莱德倡导人机共生，并在美国先进研究计划局推动分时计算和计算机联网研究。",
    "Wiener" => "诺伯特·维纳创立控制论，以反馈概念联系机器、生物体中的控制与通信现象。",
    // Mathematics
    "Euler" => "莱昂哈德·欧拉研究分析学和数论，并用七桥问题展示仅凭连通关系也能推导数学结论。",
    "Gauss" => "卡尔·弗里德里希·高斯系统发展同余理论，并用轨道计算帮助天文学家重新找到谷神星。",
    "Noether" => "埃米·诺特证明连续对称性与守恒定律之间的联系，并以理想理论推动现代抽象代数。",
    "Euclid" => "欧几里得在《几何原本》中从定义、公设出发组织几何与数论，确立了经典的演绎范式。",
    "Pascal" => "布莱兹·帕斯卡制成机械计算器，与费马通信探讨概率，还研究了液体和大气的压强。",
    "Leibniz" => "戈特弗里德·莱布尼茨独立发展微积分，推广了积分符号，并研究二进制表示法。",
    "Ramanujan" => "斯里尼瓦瑟·拉马努金发现许多关于整数分拆、无穷级数和连分数的恒等式。",
    "Fourier" => "约瑟夫·傅里叶研究热传导，发展了用正弦和余弦级数表示函数的方法。",
    "Laplace" => "皮埃尔-西蒙·拉普拉斯用数学分析研究行星运动与天体力学，也系统发展了概率论。",
    "Riemann" => "伯恩哈德·黎曼发展了流形上的几何理论，并通过研究 ζ 函数提出著名的黎曼猜想。",
    "Hilbert" => "大卫·希尔伯特重构几何公理体系，1900 年提出一系列问题，影响了此后的数学研究。",
    "Cantor" => "格奥尔格·康托尔创立集合论，证明实数不可数，揭示无穷集合也有不同的大小。",
    "Galois" => "埃瓦里斯特·伽罗瓦用群的结构刻画多项式何时能用根式求解，开创伽罗瓦理论。",
    "Fibonacci" => "莱昂纳多·斐波那契撰写《算盘书》，向欧洲读者推广印度-阿拉伯数字和十进位记数法。",
    "Descartes" => "勒内·笛卡尔在《几何学》中用代数研究曲线，是解析几何的重要奠基者。",
    "Fermat" => "皮埃尔·德·费马研究数论，提出费马小定理与费马大定理，并与帕斯卡讨论概率。",
    "Bernoulli" => "雅各布·伯努利在《猜度术》中证明了大数定律的早期形式，联系重复试验频率与概率。",
    "Lagrange" => "约瑟夫-路易·拉格朗日用分析方法重写经典力学，并发展了求约束极值的乘子法。",
    "Cauchy" => "奥古斯坦-路易·柯西用极限和收敛梳理微积分基础，并发展了复变函数积分理论。",
    "Poincare" => "亨利·庞加莱研究三体问题中的复杂轨道，奠定动力系统定性研究和代数拓扑的基础。",
    "Kolmogorov" => "安德烈·柯尔莫哥洛夫建立概率论的公理体系，也提出描述湍流惯性区的标度理论。",
    "Markov" => "安德烈·马尔可夫研究相邻事件存在依赖的随机过程，并用俄文文本示范马尔可夫链。",
    "Bayes" => "托马斯·贝叶斯研究如何用观测结果反推未知概率；相关论文在他去世后由理查德·普赖斯发表。",
    "Pythagoras" => "毕达哥拉斯在古希腊创立学派，重视数与比例；直角三角形定理以其命名，但发现早于该学派。",
    // Physics and astronomy
    "Newton" => "艾萨克·牛顿在《自然哲学的数学原理》中阐述运动定律和万有引力，并独立发展微积分。",
    "Einstein" => "阿尔伯特·爱因斯坦提出狭义与广义相对论，并用光量子解释光电效应，获诺贝尔物理学奖。",
    "Galileo" => "伽利略·伽利莱改进望远镜并观测到木星的四颗大卫星，用观测挑战了传统地心宇宙观。",
    "Kepler" => "约翰内斯·开普勒依据第谷·布拉赫的观测资料提出行星运动三定律，指出行星轨道是椭圆。",
    "Copernicus" => "尼古拉·哥白尼在《天体运行论》中提出以太阳为中心、地球自转并公转的宇宙模型。",
    "Faraday" => "迈克尔·法拉第发现电磁感应，为发电机和变压器奠定原理，并通过实验发展了场的概念。",
    "Maxwell" => "詹姆斯·克拉克·麦克斯韦统一了电与磁的描述，预言电磁波，并指出光即是一种电磁波。",
    "Planck" => "马克斯·普朗克在解释黑体辐射时提出能量交换以离散单位进行，引出了量子理论。",
    "Bohr" => "尼尔斯·玻尔用量子化能级解释氢原子光谱，并提出量子理论的互补性原理。",
    "Feynman" => "理查德·费曼提出量子力学的路径积分表述，并用费曼图直观组织粒子相互作用的计算。",
    "Fermi" => "恩里科·费米研究 β 衰变与费米统计，并领导团队实现首个受控自持核链式反应。",
    "Curie" => "玛丽·居里研究放射性，与皮埃尔·居里等人发现钋和镭，先后获诺贝尔物理学奖和化学奖。",
    "Tesla" => "尼古拉·特斯拉发明交流感应电动机，发展多相交流电系统及高频高压的特斯拉线圈。",
    "Volta" => "亚历山德罗·伏打用不同金属和电解质制成伏打电堆，得到可持续供电的早期电池。",
    "Boltzmann" => "路德维希·玻尔兹曼用大量粒子的统计行为解释热力学，并建立熵与微观状态数的联系。",
    "Heisenberg" => "维尔纳·海森堡创立矩阵力学，并提出位置和动量等物理量不可同时任意精确确定的不确定性原理。",
    "Dirac" => "保罗·狄拉克提出描述相对论性电子的狄拉克方程，其研究预言了正电子的存在。",
    "Rutherford" => "欧内斯特·卢瑟福依据金箔散射实验提出原子核模型，改变了人们对原子内部结构的认识。",
    "Meitner" => "莉泽·迈特纳与奥托·弗里施解释了铀原子核裂变，并说明了裂变释放大量能量的原因。",
    "Hubble" => "埃德温·哈勃通过造父变星证实仙女座星系位于银河系外，并发表星系距离与退行速度的关系。",
    "Herschel" => "威廉·赫歇尔于 1781 年发现天王星，后来用棱镜和温度计发现红外辐射，并巡测星云。",
    "Brahe" => "第谷·布拉赫在望远镜问世前积累了精确的行星观测资料，为开普勒发现行星运动定律提供依据。",
    "Huygens" => "克里斯蒂安·惠更斯发现土卫六、解释土星环，研制摆钟，并提出光的波动理论。",
    "Hooke" => "罗伯特·胡克在《显微图谱》中用“细胞”描述软木的微观结构，也研究了弹性形变定律。",
    // Life sciences and chemistry
    "Darwin" => "查尔斯·达尔文在《物种起源》中用自然选择解释生物演化，阐述不同物种有共同祖先。",
    "Mendel" => "格雷戈尔·孟德尔通过豌豆杂交实验分析性状如何传递，提出分离与独立分配的规律。",
    "Pasteur" => "路易·巴斯德证明微生物参与发酵，发展巴氏杀菌法，并与团队研制狂犬病疫苗。",
    "Franklin" => "罗莎琳德·富兰克林研究 DNA 的 X 射线衍射；她与雷蒙德·戈斯林取得的照片为双螺旋结构提供关键证据。",
    "Lavoisier" => "安托万·拉瓦锡以定量实验阐明氧在燃烧中的作用，推动质量守恒和现代化学命名体系的建立。",
    "Linnaeus" => "卡尔·林奈在《自然系统》等著作中系统整理生物分类，并推广由属名和种加词组成的双名法。",
    "Wallace" => "阿尔弗雷德·拉塞尔·华莱士独立提出自然选择理论，并研究亚洲与澳洲之间动物分布的界线。",
    "Cajal" => "圣地亚哥·拉蒙-卡哈尔用染色切片描绘神经元，论证神经系统由彼此独立的细胞组成。",
    "Mendeleev" => "德米特里·门捷列夫按性质和原子量整理元素周期表，留出空位并预测了尚未发现的元素。",
    "Dalton" => "约翰·道尔顿提出化学原子论，用不同元素原子按整数比结合解释化合物的组成。",
    "Boyle" => "罗伯特·波义耳用实验研究空气，给出恒温条件下固定量气体的压强与体积的反比关系。",
    "Leeuwenhoek" => "安东尼·范·列文虎克改进单透镜显微镜，细致记录了细菌和原生生物等微观生命。",
    "Nightingale" => "弗洛伦斯·南丁格尔推动近代护理专业化，用统计图展示克里米亚战争期间疾病与伤亡的关系。",
    "Vesalius" => "安德烈亚斯·维萨里通过人体解剖纠正古典解剖学错误，出版附有详细图版的《人体构造》。",
    // China
    "Zhang Heng" => "张衡是东汉天文学家，撰写《灵宪》，研究天体运行，并制作了用于感知地震的候风地动仪。",
    "Shen Kuo" => "沈括是北宋学者，《梦溪笔谈》记录了指南针磁偏角、毕昇活字印刷等观察与技术。",
    "Zu Chongzhi" => "祖冲之将圆周率精确到小数点后七位，给出密率 355/113，也制定了《大明历》。",
    "Mozi" => "墨子是战国时期墨家创始人，主张兼爱、非攻；墨家后学著作还包含逻辑和光学讨论。",
    "Lu Ban" => "鲁班又称公输般，是春秋末至战国初的工匠，在古代文献中以木工和器械制作闻名，后世奉为工匠祖师。",
    "Cai Lun" => "蔡伦是东汉宦官，据《后汉书》记载，他改进并推广了以树皮、麻头和旧布等原料造纸的方法。",
    "Bi Sheng" => "毕昇在北宋发明泥活字印刷术，用可拆卸、重复使用的字块排版，方法见于《梦溪笔谈》。",
    "Guo Shoujing" => "郭守敬是元代天文学家，改进简仪等观测仪器，参与组织测量并编制《授时历》。",
    "Li Shizhen" => "李时珍是明代医药学家，长期考订药物来源、形态和用法，编成《本草纲目》。",
    "Xu Guangqi" => "徐光启与利玛窦合译《几何原本》前六卷，也研究农政、水利和历法，著有《农政全书》。",
    "Liu Hui" => "刘徽为《九章算术》作注，解释算法原理，并用不断加倍内接多边形边数的割圆术逼近圆周率。",
    "Huang Daopo" => "黄道婆在元代从海南回到松江，推广棉纺织技术与工具，促进当地棉纺织业发展。",
    // The Islamic world and India
    "Avicenna" => "伊本·西那是波斯医师与哲学家；其《医典》系统整理医学知识，在欧亚多地长期用作教材。",
    "Al-Khwarizmi" => "花拉子米在著作中系统讲解一次与二次方程的解法；“代数”的欧洲语词源来自该书标题。",
    "Al-Biruni" => "比鲁尼研究天文学与地理，用山高和地平线俯角估算地球半径，并留下关于印度的研究。",
    "Khayyam" => "奥马尔·海亚姆用圆锥曲线研究三次方程的几何解法，并参与制定波斯贾拉利历。",
    "Aryabhata" => "阿耶波多在《阿耶波多历数书》中给出圆周率近似值，讨论地球自转并解释日月食。",
    "Brahmagupta" => "婆罗摩笈多在著作中列出零、正数与负数的运算规则，并给出圆内接四边形的面积公式。",
    // Antiquity and the Renaissance
    "Archimedes" => "阿基米德研究杠杆与浮力，并用内接和外切多边形估算圆周率的上下界。",
    "Hypatia" => "希帕提娅在古代亚历山大里亚教授哲学、数学和天文学，参与希腊数学著作的注释传统。",
    "Aristotle" => "亚里士多德系统研究三段论，也通过观察和比较动物的结构、繁殖方式撰写多部动物学著作。",
    "Socrates" => "苏格拉底以问答检验人们对德性和正义的理解，思想主要经柏拉图、色诺芬等人的作品流传。",
    "da Vinci" => "列奥纳多·达·芬奇创作《蒙娜丽莎》和《最后的晚餐》，也留下人体解剖和机械设计手稿。",
    "Humboldt" => "亚历山大·冯·洪堡考察美洲，用海拔和气候解释植物分布，推动了植物地理学的发展。",
}

/// Short Chinese biography of a known codename, including numbered reuses.
pub fn biography(codename: &str) -> Option<&'static str> {
    let codename = codename.trim();
    let base = match codename.rsplit_once(' ') {
        Some((base, suffix)) if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) => base.trim_end(),
        _ => codename,
    };
    BIOGRAPHIES.iter().find_map(|(name, bio)| name.eq_ignore_ascii_case(base).then_some(*bio))
}

/// Names offered to the model per run.
pub const SHORTLIST_LEN: usize = 12;

/// Longest name kept, in characters.
const MAX_CHARS: usize = 20;

/// A small xorshift generator; enough to shuffle a list of names.
struct Rng(u64);

impl Rng {
    /// Seeded from the process's random hasher keys and the clock, so
    /// every run differs without a `rand` dependency.
    fn new() -> Self {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        h.write_u32(std::process::id());
        Self(h.finish() | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// The pool in random order (Fisher-Yates).
    fn shuffled(&mut self) -> Vec<&'static str> {
        let mut v = FIGURES.to_vec();
        for i in (1..v.len()).rev() {
            let j = (self.next() % (i as u64 + 1)) as usize;
            v.swap(i, j);
        }
        v
    }
}

/// The whole pool in this run's random order: the first
/// [`SHORTLIST_LEN`] are offered to the model, the rest are fallbacks.
fn run_order() -> &'static [&'static str] {
    static ORDER: OnceLock<Vec<&'static str>> = OnceLock::new();
    ORDER.get_or_init(|| Rng::new().shuffled())
}

/// The names offered to the model in this run, drawn at random once.
pub fn shortlist() -> &'static [&'static str] {
    &run_order()[..SHORTLIST_LEN]
}

/// The line the system prompt carries when the `agent` tool is present.
pub fn prompt_line() -> String {
    format!(
        "Agent names for this session (give each agent you dispatch the `name` that best suits \
         its task, from this list, and never reuse one): {}.",
        shortlist().join(", ")
    )
}

/// A model-supplied name made safe to show: one line, no control
/// characters, collapsed spaces, at most [`MAX_CHARS`]. `None` when
/// nothing usable is left.
pub fn clean(name: &str) -> Option<String> {
    let words: Vec<&str> = name.split_whitespace().collect();
    let joined: String = words.join(" ").chars().filter(|c| !c.is_control()).collect();
    let cut: String = joined.chars().take(MAX_CHARS).collect();
    let cut = cut.trim().to_string();
    (!cut.is_empty()).then_some(cut)
}

/// The name an agent gets. The model's choice stands only when it is
/// one of this run's offered names and no other agent (`taken`) has it;
/// otherwise the agent gets this run's next free name. So names never
/// repeat, and are always historical figures from the pool.
pub fn choose(given: Option<&str>, taken: &[String]) -> String {
    choose_from(given, taken, run_order(), shortlist())
}

/// [`choose`] over an explicit order and offer (tests). When every name
/// in the pool is taken, they come round again numbered (`Turing 2`).
fn choose_from(given: Option<&str>, taken: &[String], order: &[&str], offered: &[&str]) -> String {
    let free = |n: &str| !taken.iter().any(|t| t.eq_ignore_ascii_case(n));
    if let Some(name) = given.and_then(clean) {
        if let Some(offer) = offered.iter().find(|o| o.eq_ignore_ascii_case(&name)) {
            if free(offer) {
                return offer.to_string();
            }
        }
    }
    (1..)
        .flat_map(|round| {
            order.iter().map(move |f| match round {
                1 => f.to_string(),
                r => format!("{f} {r}"),
            })
        })
        .find(|n| free(n))
        .expect("an unbounded sequence of distinct names")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_offered_name_wins_and_a_fallback_always_exists() {
        let order = ["Turing", "Curie", "Darwin"];
        let offered = ["Turing", "Curie"];
        assert_eq!(choose_from(Some("curie"), &[], &order, &offered), "Curie", "offered: kept, canonical case");
        assert_eq!(choose_from(Some("Darwin"), &[], &order, &offered), "Turing", "in the pool but not offered");
        assert_eq!(choose_from(Some("Marie Kondo"), &[], &order, &offered), "Turing", "not a pool figure");
        assert_eq!(choose_from(Some(" \u{1b}\n "), &[], &order, &offered), "Turing", "control-only input");
        assert_eq!(choose_from(None, &[], &order, &offered), "Turing");
        assert_eq!(clean(&"x".repeat(50)).unwrap().chars().count(), 20);
    }

    /// The bug seen in use: the model named two agents "Marie Kondo".
    /// A name another agent has is never given again, whoever asks.
    #[test]
    fn names_never_repeat_within_a_run() {
        let order = ["Turing", "Curie"];
        let offered = ["Turing", "Curie"];
        let taken = vec!["turing".to_string()];
        assert_eq!(choose_from(Some("Turing"), &taken, &order, &offered), "Curie", "taken: next free");
        assert_eq!(choose_from(None, &taken, &order, &offered), "Curie");
        let all = vec!["Turing".to_string(), "Curie".to_string()];
        assert_eq!(choose_from(Some("Curie"), &all, &order, &offered), "Turing 2");
    }

    /// Each run draws its own shortlist: different seeds give different
    /// orders, and a shortlist never repeats a name.
    #[test]
    fn runs_draw_different_shortlists() {
        let a = Rng(0x9E37_79B9_7F4A_7C15).shuffled();
        let b = Rng(0xD1B5_4A32_D192_ED03).shuffled();
        assert_ne!(a[..SHORTLIST_LEN], b[..SHORTLIST_LEN]);
        let mut seen = std::collections::HashSet::new();
        assert!(shortlist().iter().all(|n| seen.insert(*n)));
        assert_eq!(shortlist().len(), SHORTLIST_LEN);
        assert_eq!(shortlist(), shortlist(), "fixed for the run");
        assert!(prompt_line().contains(shortlist()[0]));
    }

    /// Over many draws the first name offered is spread across the pool,
    /// not stuck on one figure.
    #[test]
    fn the_first_name_is_spread_out() {
        let mut first = std::collections::HashSet::new();
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        for _ in 0..200 {
            first.insert(rng.shuffled()[0]);
        }
        assert!(first.len() > 50, "only {} distinct first names", first.len());
    }

    #[test]
    fn biographies_cover_the_pool_with_short_chinese_text() {
        for &name in FIGURES {
            let bio = biography(name).expect(name);
            assert!((20..=100).contains(&bio.chars().count()), "{name}: {bio}");
            assert!(bio.contains(|c: char| ('\u{4e00}'..='\u{9fff}').contains(&c)), "{name}: {bio}");
            assert_eq!(biography(&format!("{} 2", name.to_ascii_uppercase())), Some(bio));
        }
        assert!(biography("von Neumann 23").unwrap().contains("冯·诺伊曼"));
        for unknown in ["a1", "", "Turing junior", "Turing 2x", "Turing 2 3"] {
            assert_eq!(biography(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn pool_names_are_distinct_and_short() {
        let mut seen = std::collections::HashSet::new();
        for f in FIGURES {
            assert!(seen.insert(f.to_ascii_lowercase()), "duplicate {f}");
            assert!(f.chars().count() <= MAX_CHARS);
        }
    }
}
